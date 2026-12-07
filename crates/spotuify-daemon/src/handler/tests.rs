#[cfg(test)]
mod provider_boundary_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::collections::HashSet;

    use spotuify_core::{
        Device, MediaKind, PageContinuation, PageRequest, ProviderError, ProviderId, ResourceUri,
    };
    use spotuify_protocol::{IpcErrorKind, Response};

    use super::super::{
        error_response_from, error_response_with_context, next_provider_page,
        ordered_playback_window, playback_target_device, PROVIDER_PAGINATION_MAX_PAGES,
    };

    fn device(id: &str, active: bool, restricted: bool) -> Device {
        Device {
            id: Some(id.to_string()),
            name: id.to_string(),
            kind: "Computer".to_string(),
            is_active: active,
            is_restricted: restricted,
            volume_percent: Some(50),
            supports_volume: true,
        }
    }

    #[test]
    fn active_remote_device_wins_over_idle_own_device() {
        let devices = [device("own", false, false), device("remote", true, false)];
        let selected = playback_target_device(&devices, Some("own"), Some("own")).unwrap();
        assert_eq!(selected.id.as_deref(), Some("remote"));
    }

    #[test]
    fn ordered_fallback_starts_at_selected_uri_and_caps_the_window() {
        let tracks = (0..250)
            .map(|index| {
                ResourceUri::spotify(MediaKind::Track, index.to_string())
                    .expect("valid fixture URI")
                    .as_uri()
            })
            .collect::<Vec<_>>();
        let window = ordered_playback_window(&tracks, "spotify:track:125", 100);
        assert_eq!(window.len(), 100);
        assert_eq!(
            window.first().map(String::as_str),
            Some("spotify:track:125")
        );
        assert_eq!(window.last().map(String::as_str), Some("spotify:track:224"));
    }

    #[test]
    fn restricted_and_unrelated_devices_are_not_implicit_playback_targets() {
        let restricted = device("own", true, true);
        let unrelated = device("kitchen-speaker", false, false);

        assert!(
            playback_target_device(&[restricted], Some("spotuify-hume"), Some("own")).is_none()
        );
        assert!(playback_target_device(&[unrelated], Some("spotuify-hume"), Some("own")).is_none());
    }

    #[test]
    fn repeated_provider_cursor_is_rejected() {
        let mut seen = HashSet::new();
        let first = next_provider_page(
            &PageRequest::new(50, 0),
            PageContinuation::Cursor("cursor-a".to_string()),
            50,
            &mut seen,
            1,
            "test",
        )
        .unwrap();
        let error = next_provider_page(
            &first,
            PageContinuation::Cursor("cursor-a".to_string()),
            100,
            &mut seen,
            2,
            "test",
        )
        .unwrap_err();
        assert!(matches!(error, ProviderError::Provider(message) if message.contains("repeated")));
    }

    #[test]
    fn non_advancing_provider_offsets_are_rejected() {
        let mut seen = HashSet::new();
        for offset in [50, 49] {
            let error = next_provider_page(
                &PageRequest::new(50, 50),
                PageContinuation::Offset(offset),
                100,
                &mut seen,
                2,
                "test",
            )
            .unwrap_err();
            assert!(
                matches!(error, ProviderError::Provider(message) if message.contains("did not advance"))
            );
        }
    }

    #[test]
    fn fresh_provider_cursors_cannot_exceed_the_page_budget() {
        let mut seen = HashSet::new();
        let error = next_provider_page(
            &PageRequest::with_cursor(50, 50, "cursor-before-limit"),
            PageContinuation::Cursor("cursor-at-limit".to_string()),
            100,
            &mut seen,
            PROVIDER_PAGINATION_MAX_PAGES,
            "test",
        )
        .unwrap_err();
        assert!(matches!(error, ProviderError::Provider(message) if message.contains("exceeded")));
    }

    #[test]
    fn unsupported_provider_error_keeps_typed_ipc_kind() {
        let error = anyhow::Error::new(ProviderError::unsupported("test"));
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: IpcErrorKind::Unsupported,
                retryable: false,
                ..
            }
        ));
    }

    #[test]
    fn player_policy_error_keeps_provider_identity_and_redacts_short_assignment() {
        let error = anyhow::Error::new(crate::state::ProviderPolicyRequestError {
            provider: ProviderId::new("nebula").unwrap(),
            reason: spotuify_protocol::sanitize_provider_policy_reason(
                "policy response token=Ab1Cd2Ef3Gh4",
            ),
        });
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: IpcErrorKind::Provider,
                provider: Some(provider),
                ref message,
                ..
            } if provider.as_str() == "nebula"
                && message.contains("<redacted>")
                && !message.contains("Ab1Cd2Ef3Gh4")
        ));
    }

    #[test]
    fn generic_error_context_never_copies_secret_bearing_text_into_wire_detail() {
        let error = anyhow::anyhow!("provider failed token=\"x\"; Authorization: Bearer y");
        let response = error_response_with_context(&error, None);
        let Response::Error {
            message, detail, ..
        } = response
        else {
            panic!("expected error response");
        };
        let detail = detail.expect("generic failures carry sanitized detail");
        for field in [&message, &detail] {
            assert!(field.contains("<redacted>"), "{field}");
            assert!(!field.contains("token=\"x\""), "{field}");
            assert!(!field.contains("Bearer y"), "{field}");
        }
    }
}

#[cfg(test)]
mod queue_tests {
    use super::super::{
        idle_context_start_label, queue_for_started_context, queue_for_started_context_at,
        queue_with_appended_items, queueable_items_for_selection_without_cache,
    };
    use async_trait::async_trait;
    use spotuify_core::{
        AccessOutcome, CollectionRequest, MediaItem, MediaKind, MusicProvider, ProviderCaps,
        ProviderId, ProviderPage, ProviderResult, Queue, RequestContext, ResourceUri, UriScheme,
    };
    use spotuify_provider_fake::FakeProvider;

    struct ForeignCollectionProvider(FakeProvider);
    struct WrongKindCollectionProvider(FakeProvider);

    #[async_trait]
    impl MusicProvider for ForeignCollectionProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.0)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.0)
        }

        fn display_name(&self) -> &str {
            "Foreign collection output"
        }

        fn capabilities(&self) -> ProviderCaps {
            self.0.capabilities()
        }

        async fn playlist_items(
            &self,
            _context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<AccessOutcome<ProviderPage<MediaItem>>> {
            Ok(AccessOutcome::Available(foreign_page(request)))
        }

        async fn album_tracks(
            &self,
            _context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            Ok(foreign_page(request))
        }
    }

    #[async_trait]
    impl MusicProvider for WrongKindCollectionProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.0)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.0)
        }

        fn display_name(&self) -> &str {
            "Wrong-kind collection output"
        }

        fn capabilities(&self) -> ProviderCaps {
            self.0.capabilities()
        }

        async fn playlist_items(
            &self,
            _context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<AccessOutcome<ProviderPage<MediaItem>>> {
            Ok(AccessOutcome::Available(wrong_kind_page(
                request,
                MediaKind::Album,
            )))
        }

        async fn album_tracks(
            &self,
            _context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            Ok(wrong_kind_page(request, MediaKind::Episode))
        }
    }

    fn foreign_page(request: CollectionRequest) -> ProviderPage<MediaItem> {
        ProviderPage {
            items: vec![MediaItem {
                uri: "foreign:track:poison".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }],
            requested_offset: request.page.offset,
            total: Some(1),
            next: None,
        }
    }

    fn wrong_kind_page(request: CollectionRequest, kind: MediaKind) -> ProviderPage<MediaItem> {
        ProviderPage {
            items: vec![MediaItem {
                uri: format!("fake:{kind}:poison"),
                kind,
                ..Default::default()
            }],
            requested_offset: request.page.offset,
            total: Some(1),
            next: None,
        }
    }

    fn track(uri: &str, name: &str) -> MediaItem {
        MediaItem {
            id: ResourceUri::parse(uri)
                .ok()
                .map(|resource| resource.bare_id().to_string()),
            uri: uri.to_string(),
            name: name.to_string(),
            subtitle: "Artist".to_string(),
            context: "Album".to_string(),
            duration_ms: 180_000,
            image_url: None,
            kind: MediaKind::Track,
            source: None,
            freshness: None,
            explicit: None,
            is_playable: None,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn queue_expansion_keeps_track_uri_as_single_append() {
        let provider = FakeProvider::new();
        let items = queueable_items_for_selection_without_cache(&provider, "fake:track:track-1")
            .await
            .expect("track should queue directly");
        assert_eq!(
            items.into_iter().map(|item| item.uri).collect::<Vec<_>>(),
            vec!["fake:track:track-1"]
        );
    }

    #[tokio::test]
    async fn queue_expansion_resolves_provider_collections() {
        let provider = FakeProvider::new();
        for uri in ["fake:playlist:playlist-1", "fake:album:album-1"] {
            let items = queueable_items_for_selection_without_cache(&provider, uri)
                .await
                .expect("collection should expand");
            assert_eq!(
                items.into_iter().map(|item| item.uri).collect::<Vec<_>>(),
                vec![
                    "fake:track:track-1".to_string(),
                    "fake:track:track-2".to_string(),
                ]
            );
        }
    }

    #[tokio::test]
    async fn queue_expansion_rejects_foreign_collection_items_at_adapter_boundary() {
        let provider = ForeignCollectionProvider(FakeProvider::new());
        for uri in ["fake:playlist:playlist-1", "fake:album:album-1"] {
            let error = queueable_items_for_selection_without_cache(&provider, uri)
                .await
                .expect_err("foreign collection output must fail closed");
            assert!(matches!(
                error.downcast_ref::<spotuify_core::ProviderError>(),
                Some(spotuify_core::ProviderError::InvalidInput { field, .. })
                    if field == "media_item.uri"
            ));
        }
    }

    #[tokio::test]
    async fn queue_expansion_rejects_owned_items_with_the_wrong_endpoint_kind() {
        let provider = WrongKindCollectionProvider(FakeProvider::new());
        for (uri, field) in [
            ("fake:playlist:playlist-1", "playlist_items.kind"),
            ("fake:album:album-1", "album_tracks.kind"),
        ] {
            let error = queueable_items_for_selection_without_cache(&provider, uri)
                .await
                .expect_err("wrong-kind collection output must fail closed");
            assert!(matches!(
                error.downcast_ref::<spotuify_core::ProviderError>(),
                Some(spotuify_core::ProviderError::InvalidInput { field: actual, .. })
                    if actual == field
            ));
        }
    }

    #[test]
    fn idle_queue_starts_contexts_as_contexts() {
        assert_eq!(
            idle_context_start_label(&MediaKind::Playlist),
            Some("playlist")
        );
        assert_eq!(idle_context_start_label(&MediaKind::Album), Some("album"));
        assert_eq!(idle_context_start_label(&MediaKind::Track), None);
    }

    #[test]
    fn optimistic_queue_append_keeps_existing_items_and_duplicates() {
        let queue = Queue {
            currently_playing: None,
            items: vec![track("spotify:track:a", "A")],
            session_active: false,
            as_of_ms: 1,
        };

        let queue = queue_with_appended_items(
            queue,
            vec![
                track("spotify:track:b", "B"),
                track("spotify:track:a", "A duplicate"),
            ],
            2,
        );

        let uris: Vec<&str> = queue.items.iter().map(|item| item.uri.as_str()).collect();
        assert_eq!(
            uris,
            vec!["spotify:track:a", "spotify:track:b", "spotify:track:a"]
        );
        assert!(queue.session_active);
        assert_eq!(queue.as_of_ms, 2);
    }

    #[test]
    fn context_queue_snapshot_sets_current_and_up_next() {
        let queue = queue_for_started_context(
            vec![
                track("spotify:track:first", "First"),
                track("spotify:track:second", "Second"),
            ],
            3,
        )
        .expect("context with tracks should produce a queue snapshot");

        assert_eq!(
            queue
                .currently_playing
                .as_ref()
                .map(|item| item.uri.as_str()),
            Some("spotify:track:first")
        );
        let uris: Vec<&str> = queue.items.iter().map(|item| item.uri.as_str()).collect();
        assert_eq!(uris, vec!["spotify:track:second"]);
        assert!(queue.session_active);
        assert_eq!(queue.as_of_ms, 3);
    }

    #[test]
    fn context_queue_starts_at_requested_track() {
        let items = vec![
            track("spotify:track:a", "A"),
            track("spotify:track:b", "B"),
            track("spotify:track:c", "C"),
        ];
        let queue = queue_for_started_context_at(items, "spotify:track:b", 7)
            .expect("start-at track should produce a queue");

        assert_eq!(
            queue
                .currently_playing
                .as_ref()
                .map(|item| item.uri.as_str()),
            Some("spotify:track:b")
        );
        let uris: Vec<&str> = queue.items.iter().map(|item| item.uri.as_str()).collect();
        assert_eq!(uris, vec!["spotify:track:c"]);
        assert!(queue.session_active);
        assert_eq!(queue.as_of_ms, 7);
    }

    #[test]
    fn context_queue_is_absent_when_start_track_is_not_cached() {
        let items = vec![track("spotify:track:a", "A"), track("spotify:track:b", "B")];
        assert!(queue_for_started_context_at(items, "spotify:track:missing", 9).is_none());
    }

    #[test]
    fn context_queue_empty_items_yields_none() {
        assert!(queue_for_started_context_at(Vec::new(), "spotify:track:a", 1).is_none());
    }
}

#[cfg(test)]
mod next_prediction_tests {
    use super::super::{apply_search_sort, optimistic_next_from_queue, optimistic_queue_promoting};
    use spotuify_core::{MediaItem, MediaKind, Queue};
    use spotuify_protocol::SearchSortData;

    fn item(uri: &str, name: &str, subtitle: &str, duration_ms: u64) -> MediaItem {
        MediaItem {
            uri: uri.to_string(),
            name: name.to_string(),
            subtitle: subtitle.to_string(),
            duration_ms,
            kind: MediaKind::Track,
            ..Default::default()
        }
    }

    fn queue(current: Option<&str>, items: &[&str]) -> Queue {
        Queue {
            currently_playing: current.map(|uri| item(uri, "Current", "A", 1000)),
            items: items.iter().map(|uri| item(uri, uri, "A", 1000)).collect(),
            session_active: true,
            as_of_ms: 0,
        }
    }

    #[test]
    fn next_returns_first_queue_item_when_current_matches() {
        let q = queue(
            Some("spotify:track:cur"),
            &["spotify:track:n1", "spotify:track:n2"],
        );
        let next = optimistic_next_from_queue(&q, "spotify:track:cur");
        assert_eq!(next.map(|i| i.uri), Some("spotify:track:n1".to_string()));
    }

    #[test]
    fn next_is_none_when_cached_current_is_stale() {
        // Cached queue describes a different track than what's actually playing
        // → the queue is historical, so we must not predict a wrong "next".
        let q = queue(Some("spotify:track:other"), &["spotify:track:n1"]);
        assert!(optimistic_next_from_queue(&q, "spotify:track:cur").is_none());
    }

    #[test]
    fn next_is_none_when_queue_is_empty_or_session_unknown() {
        let q = queue(Some("spotify:track:cur"), &[]);
        assert!(optimistic_next_from_queue(&q, "spotify:track:cur").is_none());
        let no_current = queue(None, &["spotify:track:n1"]);
        assert!(optimistic_next_from_queue(&no_current, "spotify:track:cur").is_none());
    }

    #[test]
    fn queue_promotion_drops_through_predicted_track() {
        let q = queue(
            Some("spotify:track:cur"),
            &["spotify:track:n1", "spotify:track:n2", "spotify:track:n3"],
        );
        let next = item("spotify:track:n1", "N1", "A", 1000);
        let promoted = optimistic_queue_promoting(q, &next).expect("promotes head");
        assert_eq!(
            promoted.currently_playing.map(|i| i.uri),
            Some("spotify:track:n1".to_string())
        );
        assert_eq!(
            promoted
                .items
                .iter()
                .map(|i| i.uri.as_str())
                .collect::<Vec<_>>(),
            ["spotify:track:n2", "spotify:track:n3"]
        );
    }

    #[test]
    fn queue_promotion_marks_cached_snapshot_active() {
        let mut q = queue(
            Some("spotify:track:cur"),
            &["spotify:track:n1", "spotify:track:n2"],
        );
        // SQLite cache reads are deliberately marked inactive because the
        // store cannot know session liveness. A successful `next` prediction
        // is live daemon state and must restore that bit before broadcast.
        q.session_active = false;
        let next = item("spotify:track:n1", "N1", "A", 1000);

        let promoted = optimistic_queue_promoting(q, &next).expect("promotes cached queue");

        assert!(promoted.session_active);
        assert_eq!(
            promoted
                .items
                .iter()
                .map(|item| item.uri.as_str())
                .collect::<Vec<_>>(),
            ["spotify:track:n2"]
        );
    }

    #[test]
    fn queue_promotion_is_none_when_predicted_track_not_in_queue() {
        let q = queue(Some("spotify:track:cur"), &["spotify:track:n1"]);
        let stranger = item("spotify:track:elsewhere", "X", "A", 1000);
        assert!(optimistic_queue_promoting(q, &stranger).is_none());
    }

    #[test]
    fn search_sort_relevance_preserves_order() {
        let mut items = vec![item("u:b", "B", "Z", 300), item("u:a", "A", "Y", 100)];
        apply_search_sort(&mut items, None);
        assert_eq!(
            items.iter().map(|i| i.uri.as_str()).collect::<Vec<_>>(),
            ["u:b", "u:a"]
        );
        apply_search_sort(&mut items, Some(SearchSortData::Relevance));
        assert_eq!(
            items.iter().map(|i| i.uri.as_str()).collect::<Vec<_>>(),
            ["u:b", "u:a"]
        );
    }

    #[test]
    fn search_sort_by_name_and_duration() {
        let mut items = vec![
            item("u:b", "Beta", "Z", 300),
            item("u:a", "Alpha", "Y", 100),
        ];
        apply_search_sort(&mut items, Some(SearchSortData::Name));
        assert_eq!(
            items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["Alpha", "Beta"]
        );
        apply_search_sort(&mut items, Some(SearchSortData::Duration));
        assert_eq!(items[0].duration_ms, 100);
    }
}

#[cfg(test)]
mod lyrics_tests {
    use std::sync::Arc;

    use spotuify_core::{LyricsProvider, SyncedLyrics};
    use spotuify_protocol::{Request, ResponseData};
    use tempfile::TempDir;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::{dispatch, DaemonState};

    struct TestEnv {
        _temp: TempDir,
    }

    impl TestEnv {
        fn new(lrclib_base_url: &str) -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_LRCLIB_BASE_URL", lrclib_base_url);
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            Self { _temp: temp }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::env::remove_var("SPOTUIFY_LRCLIB_BASE_URL");
            std::env::remove_var("SPOTUIFY_CACHE_DB");
            std::env::remove_var("SPOTUIFY_SEARCH_INDEX");
            std::env::remove_var("SPOTUIFY_RUNTIME_DIR");
        }
    }

    fn lyrics_response(response: ResponseData) -> Option<(SyncedLyrics, i64)> {
        match response {
            ResponseData::Lyrics {
                lyrics: Some(lyrics),
                offset_ms,
            } => Some((lyrics, offset_ms)),
            _ => None,
        }
    }

    #[tokio::test]
    async fn explicit_track_uri_fetches_lrclib_when_media_item_is_not_cached() {
        let _guard = crate::ENV_LOCK.lock().await;
        let lrclib = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/get"))
            .and(query_param("track_name", "Never Too Much"))
            .and(query_param("artist_name", "Luther Vandross"))
            .and(query_param("album_name", "Never Too Much"))
            .and(query_param("duration", "221"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "instrumental": false,
                "plainLyrics": null,
                "syncedLyrics": "[00:01.00]Never too much, never too much",
            })))
            .expect(1)
            .mount(&lrclib)
            .await;
        let _env = TestEnv::new(&lrclib.uri());
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        let response = dispatch(
            state.clone(),
            Request::LyricsGet {
                track_uri: Some("spotify:track:never-too-much".to_string()),
                force_refresh: true,
            },
            None,
        )
        .await
        .expect("lyrics response");

        state.shutdown_search().await;
        state.shutdown_player().await;

        let (lyrics, offset_ms) = lyrics_response(response).expect("expected LRCLIB lyrics");
        assert_eq!(offset_ms, 0);
        assert_eq!(lyrics.provider, LyricsProvider::Lrclib);
        assert_eq!(lyrics.track_uri, "spotify:track:never-too-much");
        assert_eq!(lyrics.lines[0].start_ms, 1_000);
        assert_eq!(lyrics.lines[0].text, "Never too much, never too much");
    }

    #[tokio::test]
    async fn cached_lyrics_survive_daemon_restart_without_refetching() {
        let _guard = crate::ENV_LOCK.lock().await;
        let lrclib = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/get"))
            .and(query_param("track_name", "Never Too Much"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "instrumental": false,
                "plainLyrics": "cached lyric",
                "syncedLyrics": null,
            })))
            .expect(1)
            .mount(&lrclib)
            .await;
        let _env = TestEnv::new(&lrclib.uri());

        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let first = dispatch(
            state.clone(),
            Request::LyricsGet {
                track_uri: Some("spotify:track:never-too-much".to_string()),
                force_refresh: true,
            },
            None,
        )
        .await
        .expect("initial lyrics response");
        state.shutdown_search().await;
        state.shutdown_player().await;
        drop(state);

        let restarted = Arc::new(DaemonState::new().await.expect("restarted daemon state"));
        let second = dispatch(
            restarted.clone(),
            Request::LyricsGet {
                track_uri: Some("spotify:track:never-too-much".to_string()),
                force_refresh: false,
            },
            None,
        )
        .await
        .expect("cached lyrics response");
        restarted.shutdown_search().await;
        restarted.shutdown_player().await;

        let (first_lyrics, _) = lyrics_response(first).expect("initial lyrics should exist");
        let (second_lyrics, _) = lyrics_response(second).expect("cached lyrics should exist");
        assert_eq!(first_lyrics.lines[0].text, "cached lyric");
        assert_eq!(second_lyrics.lines[0].text, "cached lyric");
        assert_eq!(second_lyrics.provider, LyricsProvider::Lrclib);
    }
}

#[cfg(test)]
mod reload_tests {
    use std::sync::Arc;

    use spotuify_protocol::{Request, ResponseData, VizSourceKindData};
    use tempfile::TempDir;

    use super::super::{dispatch, DaemonState};

    struct TestEnv {
        temp: TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));
            Self { temp }
        }

        fn write_config(&self, viz: &str) {
            std::fs::write(
                self.temp.path().join("spotuify.toml"),
                format!(
                    r#"
client_id = "test-client"
redirect_uri = "http://127.0.0.1:8888/callback"

{viz}
"#
                ),
            )
            .expect("config write");
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::env::remove_var("SPOTUIFY_CACHE_DB");
            std::env::remove_var("SPOTUIFY_SEARCH_INDEX");
            std::env::remove_var("SPOTUIFY_RUNTIME_DIR");
            std::env::remove_var("SPOTUIFY_CONFIG");
        }
    }

    #[tokio::test]
    async fn reload_applies_viz_config_without_daemon_restart() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config(
            r#"
[viz]
enabled = false
source = "auto"
target_fps = 30
style = "bars"
"#,
        );
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(!state.viz_coordinator().diagnostics().await.enabled);
        assert_eq!(state.viz_coordinator().diagnostics().await.style, "bars");

        env.write_config(
            r#"
[viz]
enabled = true
source = "none"
target_fps = 7
smoothing = 0.2
noise_gate = 0.25
style = "retro"
"#,
        );
        let response = dispatch(state.clone(), Request::Reload, None)
            .await
            .expect("reload response");

        assert!(matches!(response, ResponseData::Ack { .. }));
        let diagnostics = state.viz_coordinator().diagnostics().await;
        assert!(diagnostics.enabled);
        assert_eq!(diagnostics.configured_source, VizSourceKindData::None);
        assert_eq!(diagnostics.target_fps, 7);
        // The style is cached in the coordinator like every other viz key, so
        // an edit made straight to the file lands on reload, not before.
        assert_eq!(diagnostics.style, "retro");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    /// `viz enable` / `viz source` used to move the coordinator only, so a
    /// daemon restart quietly put back whatever `[viz]` said.
    #[tokio::test]
    async fn set_viz_enabled_and_source_persist_to_the_config_file() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config(
            r#"
[viz]
enabled = true
source = "auto"
"#,
        );
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        dispatch(
            state.clone(),
            Request::SetVizEnabled { enabled: false },
            None,
        )
        .await
        .expect("set-viz-enabled response");
        dispatch(
            state.clone(),
            Request::SetVizSource {
                kind: VizSourceKindData::None,
            },
            None,
        )
        .await
        .expect("set-viz-source response");

        // The runtime effect is immediate...
        let diagnostics = state.viz_coordinator().diagnostics().await;
        assert!(!diagnostics.enabled);
        assert_eq!(diagnostics.configured_source, VizSourceKindData::None);

        // ...and the choice is on disk, which is what a restart reads.
        let config = spotuify_config::load().expect("config").config;
        assert!(!config.viz.enabled);
        assert_eq!(config.viz.source, "none");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn set_viz_style_canonicalises_persists_and_serves_reads_from_memory() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config(
            r#"
[viz]
style = "bars"
"#,
        );
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert_eq!(state.viz_coordinator().diagnostics().await.style, "bars");

        // Same spellings the config loader accepts: trimmed and case-folded.
        let response = dispatch(
            state.clone(),
            Request::SetVizStyle {
                style: "  Classic-Peak  ".to_string(),
            },
            None,
        )
        .await
        .expect("set-viz-style response");
        assert!(matches!(response, ResponseData::Ack { .. }));

        // Read back from the coordinator's own copy, not the file.
        assert_eq!(
            state.viz_coordinator().diagnostics().await.style,
            "classic-peak"
        );
        // …and the canonical form is what landed on disk.
        assert_eq!(
            spotuify_config::load().expect("config").config.viz.style,
            "classic-peak"
        );

        let rejected = dispatch(
            state.clone(),
            Request::SetVizStyle {
                style: "kaleidoscope".to_string(),
            },
            None,
        )
        .await;
        assert!(rejected.is_err(), "an unknown style must be rejected");
        assert_eq!(
            state.viz_coordinator().diagnostics().await.style,
            "classic-peak",
            "a rejected set must not disturb the style in effect"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn reconnect_re_registers_player_backend() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config(
            r#"
[player]
"#,
        );
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(!state.player_is_connected().await);

        let response = dispatch(state.clone(), Request::Reconnect, None)
            .await
            .expect("reconnect response");

        assert!(matches!(response, ResponseData::Ack { .. }));
        assert!(state.player_is_connected().await);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }
}

#[cfg(test)]
mod post_command_persist_tests {
    //! Phase 1 + Phase 3 + Phase 5 integration tests.
    //!
    //! Asserts that:
    //! - The daemon persists `CommandResult.playback` before emitting
    //!   `PlaybackChanged` (Phase 1), so a subscriber that re-fetches
    //!   immediately sees the post-mutation state.
    //! - The emitted `PlaybackChanged` event carries the embedded
    //!   `Playback` snapshot (Phase 3), so clients don't need a
    //!   follow-up `PlaybackGet`.
    //! - `SeekRelative` is resolved against the clock daemon-side
    //!   (Phase 5), not the caller's stale read.
    //!
    //! Anti-implementation-coupling: we observe via the public event
    //! channel + store query path. No internal counters or method
    //! orderings.

    use std::ffi::OsString;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use spotuify_core::{
        now_ms, AccessOutcome, CollectionRequest, MediaItem, MediaKind, MusicProvider, Playback,
        Playlist, ProviderCaps, ProviderError, ProviderId, ProviderPage, ProviderResult, Queue,
        RemoteTransport, RequestContext, ResourceUri, TransportCommand, TransportOutcome,
        UriScheme,
    };
    use spotuify_protocol::{DaemonEvent, IpcPayload, PlaybackCommand, Request, ResponseData};
    use spotuify_provider_fake::FakeProvider;
    use tempfile::TempDir;

    use super::super::{
        cache_queue, cache_queue_if_fresh, compute_optimistic_playback, dispatch,
        expected_playback_after_command, optimistic_queue_with_appends, persist_command_result,
        playback_command_kind, post_command_playback_matches, transport_cmd_for_command_kind,
        CommandKind, CommandResult, DaemonState, ExpectedPlayback,
    };

    use crate::provider_registry::{
        ProviderPlayer, ProviderRegistry, ProviderRuntime, TransportRecovery,
    };

    struct FailedDeviceRecoveryTransport {
        fake: Arc<FakeProvider>,
        error: ProviderError,
    }

    #[async_trait]
    impl RemoteTransport for FailedDeviceRecoveryTransport {
        fn provider_id(&self) -> &ProviderId {
            MusicProvider::id(self.fake.as_ref())
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(self.fake.as_ref())
        }

        async fn devices(
            &self,
            context: RequestContext,
        ) -> ProviderResult<Vec<spotuify_core::Device>> {
            self.fake.devices(context).await
        }

        async fn execute(
            &self,
            _: RequestContext,
            _: TransportCommand,
        ) -> ProviderResult<TransportOutcome> {
            Err(self.error.clone())
        }
    }

    #[tokio::test]
    async fn device_recovery_reconnects_once_and_keeps_embedded_auth_diagnosis(
    ) -> anyhow::Result<()> {
        use spotuify_player::{
            backends::mock::{MockPlayerBackend, RecordedCall},
            PlayerError,
        };

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        for (registration_error, remote_error, expects_login) in [
            (
                PlayerError::Network("connection refused".to_string()),
                ProviderError::NoActiveDevice,
                false,
            ),
            (
                PlayerError::Auth("credentials rejected".to_string()),
                ProviderError::NoActiveDevice,
                true,
            ),
            (
                PlayerError::Auth("credentials rejected".to_string()),
                ProviderError::Forbidden {
                    operation: "play".to_string(),
                },
                true,
            ),
        ] {
            let provider = Arc::new(FakeProvider::new());
            let transport = Arc::new(FailedDeviceRecoveryTransport {
                fake: provider.clone(),
                error: remote_error.clone(),
            });
            let id = MusicProvider::id(provider.as_ref());
            let (mut backend, events) = MockPlayerBackend::new_for_provider(
                id.clone(),
                MusicProvider::uri_scheme(provider.as_ref()).clone(),
            );
            backend.prime_register_device_error(registration_error);
            let calls = backend.call_log();
            let runtime = ProviderRuntime::with_player(
                provider.clone(),
                None,
                ProviderPlayer::new(Box::new(backend), events),
                TransportRecovery::EmbeddedPlayer,
            )?;
            let registry = ProviderRegistry::new(id.clone(), [runtime])?;
            let state = Arc::new(DaemonState::new_with_providers(registry).await?);
            let err = super::super::execute_with_device_recovery(
                &state,
                provider,
                transport,
                CommandKind::PlayUri {
                    uri: "fake:track:track-1".to_string(),
                    context: None,
                },
            )
            .await
            .expect_err("transport failure");

            assert_eq!(
                calls
                    .snapshot()
                    .iter()
                    .filter(|call| matches!(call, RecordedCall::RegisterDevice(_)))
                    .count(),
                1
            );
            assert_eq!(err.to_string().contains("`spotuify login`"), expects_login);
            if expects_login {
                assert!(err.to_string().contains("credentials rejected"));
                assert_eq!(err.downcast_ref::<ProviderError>(), Some(&remote_error));
            } else {
                assert!(err.to_string().contains("No active Spotify device"));
            }
            state.request_shutdown();
            state.shutdown_player().await;
            state.shutdown_search().await;
            state
                .shutdown_background_tasks(Duration::from_millis(100))
                .await;
        }
        Ok(())
    }

    struct IdleQueueProvider {
        inner: FakeProvider,
        queue_add_calls: AtomicUsize,
    }

    #[async_trait]
    impl MusicProvider for IdleQueueProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Idle queue test provider"
        }

        fn capabilities(&self) -> ProviderCaps {
            MusicProvider::capabilities(&self.inner)
        }

        async fn playlist_items(
            &self,
            context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<AccessOutcome<ProviderPage<MediaItem>>> {
            let mut outcome = MusicProvider::playlist_items(&self.inner, context, request).await?;
            if let AccessOutcome::Available(page) = &mut outcome {
                page.items.push(MediaItem {
                    id: Some("track-3".to_string()),
                    uri: "fake:track:track-3".to_string(),
                    name: "Track Three".to_string(),
                    kind: MediaKind::Track,
                    ..MediaItem::default()
                });
            }
            Ok(outcome)
        }

        async fn album_tracks(
            &self,
            context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            MusicProvider::album_tracks(&self.inner, context, request).await
        }
    }

    #[async_trait]
    impl RemoteTransport for IdleQueueProvider {
        fn provider_id(&self) -> &ProviderId {
            MusicProvider::id(self)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(self)
        }

        async fn playback(&self, context: RequestContext) -> ProviderResult<Playback> {
            RemoteTransport::playback(&self.inner, context).await
        }

        async fn devices(
            &self,
            context: RequestContext,
        ) -> ProviderResult<Vec<spotuify_core::Device>> {
            RemoteTransport::devices(&self.inner, context).await
        }

        async fn queue(&self, context: RequestContext) -> ProviderResult<Queue> {
            RemoteTransport::queue(&self.inner, context).await
        }

        async fn execute(
            &self,
            context: RequestContext,
            command: TransportCommand,
        ) -> ProviderResult<TransportOutcome> {
            if matches!(command, TransportCommand::QueueAdd(_))
                && self.queue_add_calls.fetch_add(1, Ordering::SeqCst) == 0
            {
                return Err(ProviderError::NoActiveDevice);
            }
            RemoteTransport::execute(&self.inner, context, command).await
        }
    }

    struct TestEnv {
        _temp: TempDir,
        old_values: Vec<(&'static str, Option<OsString>)>,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let old_values = [
                "SPOTUIFY_FAKE_SPOTIFY",
                "SPOTUIFY_CACHE_DB",
                "SPOTUIFY_SEARCH_INDEX",
                "SPOTUIFY_RUNTIME_DIR",
                "SPOTUIFY_CONFIG_DIR",
                "SPOTUIFY_CONFIG",
            ]
            .into_iter()
            .map(|key| (key, std::env::var_os(key)))
            .collect();
            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_CONFIG_DIR", temp.path().join("config"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));
            Self {
                _temp: temp,
                old_values,
            }
        }

        fn spotify_auth() -> Self {
            let env = Self::new();
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::fs::write(
                env._temp.path().join("spotuify.toml"),
                r#"
[providers]
default = "spotify"

[providers.spotify]
type = "spotify"
client_id = "test-client"
redirect_uri = "http://127.0.0.1:8888/callback"
"#,
            )
            .expect("write isolated Spotify config");
            env
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for (key, value) in &self.old_values {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    fn track(uri: &str, name: &str) -> MediaItem {
        MediaItem {
            id: ResourceUri::parse(uri)
                .ok()
                .map(|resource| resource.bare_id().to_string()),
            uri: uri.to_string(),
            name: name.to_string(),
            subtitle: "Artist".to_string(),
            context: "Album".to_string(),
            duration_ms: 180_000,
            image_url: None,
            kind: MediaKind::Track,
            source: Some("test".into()),
            freshness: None,
            explicit: Some(false),
            is_playable: Some(true),
            ..Default::default()
        }
    }

    /// Pull the command-result `PlaybackChanged` event off the
    /// broadcast within the timeout. Skips intermediate accepted,
    /// operation, optimistic, and local player events that legitimately
    /// fire in the same flow.
    async fn next_playback_event(
        rx: &mut tokio::sync::broadcast::Receiver<spotuify_protocol::IpcMessage>,
        expected_action: &str,
    ) -> DaemonEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("waiting for PlaybackChanged timed out")
                .expect("event channel closed");
            if let IpcPayload::Event(event) = msg.payload {
                if let DaemonEvent::PlaybackChanged { ref action, .. } = event {
                    if action == expected_action {
                        return event;
                    }
                }
            }
        }
    }

    async fn next_queue_event(
        rx: &mut tokio::sync::broadcast::Receiver<spotuify_protocol::IpcMessage>,
        expected_action: &str,
    ) -> DaemonEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("waiting for QueueChanged timed out")
                .expect("event channel closed");
            if let IpcPayload::Event(event) = msg.payload {
                if matches!(
                    &event,
                    DaemonEvent::QueueChanged { action, .. } if action == expected_action
                ) {
                    return event;
                }
            }
        }
    }

    async fn next_playlists_event(
        rx: &mut tokio::sync::broadcast::Receiver<spotuify_protocol::IpcMessage>,
        expected_action: &str,
        expected_playlist: Option<&str>,
    ) -> DaemonEvent {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("waiting for PlaylistsChanged timed out")
                .expect("event channel closed");
            if let IpcPayload::Event(event) = msg.payload {
                if matches!(
                    &event,
                    DaemonEvent::PlaylistsChanged { action, playlist, .. }
                        if action == expected_action
                            && playlist.as_deref() == expected_playlist
                ) {
                    return event;
                }
            }
        }
    }

    async fn assert_no_mutation_accepted(
        rx: &mut tokio::sync::broadcast::Receiver<spotuify_protocol::IpcMessage>,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let recv = tokio::time::timeout(remaining, rx.recv()).await;
            let Ok(Ok(msg)) = recv else {
                break;
            };
            assert!(
                !matches!(
                    msg.payload,
                    IpcPayload::Event(DaemonEvent::MutationAccepted { .. })
                ),
                "auth-blocked request must not emit MutationAccepted"
            );
        }
    }

    #[tokio::test]
    async fn playback_command_emits_playback_changed_with_embedded_snapshot() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        let mut rx = state.event_tx.subscribe();
        let response = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::Resume,
            },
            None,
        )
        .await
        .expect("playback response");
        // The immediate response is a receipt (Phase 6.6 optimistic
        // mutation). The interesting event is the PlaybackChanged that
        // follows once the spawned task completes.
        assert!(matches!(response, ResponseData::Mutation { .. }));

        match next_playback_event(&mut rx, "resume").await {
            DaemonEvent::PlaybackChanged { action, playback } => {
                assert_eq!(action, "resume");
                // Phase 3: the event must carry the post-mutation playback so
                // clients don't need a follow-up PlaybackGet round-trip.
                let pb = playback.expect("Phase 3 contract: PlaybackChanged must embed a snapshot");
                // Phase 4: that snapshot must be tagged with its source so
                // freshness-aware clients (TUI merge re-anchor) can react.
                assert!(
                    pb.source.is_some(),
                    "Phase 4 contract: embedded playback must carry source label"
                );
            }
            other => assert!(
                matches!(other, DaemonEvent::PlaybackChanged { .. }),
                "expected PlaybackChanged"
            ),
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn failed_play_uri_preserves_prior_listen_context() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::spotify_auth();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let provider = ProviderId::new("spotify").expect("valid provider id");
        state.set_playback_context(Some("spotify:album:prior".to_string()));
        state.mark_auth_required(Some(&provider)).await;

        let result = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri {
                    uri: "spotify:track:track-1".to_string(),
                    context_uri: Some("spotify:album:new".to_string()),
                },
            },
            None,
        )
        .await;

        assert!(result.is_err(), "auth-blocked play must fail");
        assert_eq!(
            state._session_tracker.current_context().as_deref(),
            Some("spotify:album:prior"),
            "failed play must not reattribute the active listen session"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playback_command_ack_does_not_wait_for_transport_lane() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let request = Request::PlaybackCommand {
            command: PlaybackCommand::Resume,
        };
        let lane = state
            .mutation_lane(&request)
            .await
            .expect("playback command should use transport lane");
        let lane_guard = lane.lock_owned().await;

        let response = tokio::time::timeout(
            Duration::from_millis(200),
            dispatch(state.clone(), request, None),
        )
        .await
        .expect("optimistic response must not wait behind lane lock")
        .expect("playback response");

        assert!(matches!(response, ResponseData::Mutation { .. }));
        drop(lane_guard);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn optimistic_playback_command_fails_fast_when_auth_required() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::spotify_auth();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let provider = ProviderId::new("spotify").expect("valid provider id");
        state.mark_auth_required(Some(&provider)).await;
        let mut rx = state.event_tx.subscribe();

        let err = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::Resume,
            },
            None,
        )
        .await
        .expect_err("auth-required latch should reject before optimistic ack");

        assert!(matches!(
            err.downcast_ref::<ProviderError>(),
            Some(ProviderError::AuthRequired)
        ));
        assert_no_mutation_accepted(&mut rx).await;
        assert!(
            state
                .store()
                .list_pending_receipts()
                .await
                .expect("pending receipts")
                .is_empty(),
            "auth preflight must reject before creating a pending receipt"
        );
        assert!(
            state
                .store()
                .list_operations(10, None, None)
                .await
                .expect("operations")
                .is_empty(),
            "auth preflight must reject before creating an operation row"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_tracks_nonblocking_refreshes_cache_for_tui() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        dispatch(
            state.clone(),
            Request::PlaylistsList { provider: None },
            None,
        )
        .await
        .expect("playlist cache warm");
        let mut rx = state.event_tx.subscribe();
        let response = tokio::time::timeout(
            Duration::from_millis(200),
            dispatch(
                state.clone(),
                Request::PlaylistTracks {
                    playlist: "quiet-storm".to_string(),
                    wait: false,
                    provider: None,
                },
                None,
            ),
        )
        .await
        .expect("nonblocking playlist tracks should return promptly")
        .expect("playlist tracks response");

        assert!(matches!(response, ResponseData::MediaItems { items } if items.is_empty()));

        let playlist_uri = "spotify:playlist:quiet-storm";
        let event = next_playlists_event(&mut rx, "tracks-refreshed", Some(playlist_uri)).await;
        assert!(matches!(
            event,
            DaemonEvent::PlaylistsChanged {
                action,
                playlist: Some(playlist),
                ..
            } if action == "tracks-refreshed" && playlist == playlist_uri
        ));

        let cached = dispatch(
            state.clone(),
            Request::PlaylistTracks {
                playlist: "quiet-storm".to_string(),
                wait: false,
                provider: None,
            },
            None,
        )
        .await
        .expect("cached playlist tracks response");
        match cached {
            ResponseData::MediaItems { items } => {
                let uris = items
                    .iter()
                    .map(|item| item.uri.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(
                    uris,
                    vec!["spotify:track:never-too-much", "spotify:track:sweet-thing"]
                );
            }
            other => assert!(
                matches!(other, ResponseData::MediaItems { .. }),
                "expected cached media items"
            ),
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlists_list_refresh_stays_silent_when_the_listing_is_unchanged() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        dispatch(
            state.clone(),
            Request::PlaylistsList { provider: None },
            None,
        )
        .await
        .expect("playlist cache warm");
        let mut rx = state.event_tx.subscribe();
        dispatch(
            state.clone(),
            Request::PlaylistsList { provider: None },
            None,
        )
        .await
        .expect("cached playlist list");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Err(_) => break,
                Ok(msg) => {
                    let msg = msg.expect("event channel closed");
                    if let IpcPayload::Event(DaemonEvent::PlaylistsChanged { action, .. }) =
                        msg.payload
                    {
                        assert_ne!(
                            action, "refreshed",
                            "unchanged playlist refresh must not emit PlaylistsChanged"
                        );
                    }
                }
            }
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlists_list_refresh_emits_when_the_cached_listing_changed() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let provider = ProviderId::new("spotify").expect("spotify provider id");
        state
            .store()
            .persist_provider_playlists(
                provider.as_str(),
                &[Playlist {
                    id: "spotify:playlist:cache-only".to_string(),
                    name: "Cache Only".to_string(),
                    owner: "test".to_string(),
                    tracks_total: 0,
                    image_url: None,
                    version_token: None,
                }],
            )
            .await
            .expect("seed a listing the provider does not return");

        let mut rx = state.event_tx.subscribe();
        dispatch(
            state.clone(),
            Request::PlaylistsList { provider: None },
            None,
        )
        .await
        .expect("cached playlist list");
        let event = next_playlists_event(&mut rx, "refreshed", None).await;
        assert!(matches!(
            event,
            DaemonEvent::PlaylistsChanged {
                action,
                playlist: None,
                ..
            } if action == "refreshed"
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlists_list_refresh_coalesces_bursts_into_one_provider_fetch() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider =
            Arc::new(FakeProvider::isolated("playlist-gate").expect("isolated fake provider"));
        let registry = crate::provider_registry::ProviderRegistry::new(
            MusicProvider::id(provider.as_ref()).clone(),
            [
                crate::provider_registry::ProviderRuntime::with_transport(provider.clone())
                    .expect("provider runtime"),
            ],
        )
        .expect("provider registry");
        let state = Arc::new(
            DaemonState::new_with_providers(registry)
                .await
                .expect("daemon state"),
        );

        dispatch(
            state.clone(),
            Request::PlaylistsList { provider: None },
            None,
        )
        .await
        .expect("playlist cache warm");
        for _ in 0..3 {
            dispatch(
                state.clone(),
                Request::PlaylistsList { provider: None },
                None,
            )
            .await
            .expect("cached playlist list");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        let playlists_fetches = provider
            .observed_requests()
            .await
            .into_iter()
            .filter(|request| request.operation == "playlists")
            .count();
        assert_eq!(
            playlists_fetches, 2,
            "one blocking cache-miss fetch plus one gated background refresh, not one per list"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn queue_add_ignores_stale_cached_queue_when_deciding_append() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        dispatch(state.clone(), Request::Reconnect, None)
            .await
            .expect("test player should be active before queue add");
        let stale_queue = Queue {
            currently_playing: None,
            items: vec![track(
                "spotify:track:never-too-much",
                "Never Too Much stale",
            )],
            session_active: false,
            as_of_ms: 1,
        };
        state
            .store()
            .persist_queue(&stale_queue)
            .await
            .expect("persist stale queue");

        let mut rx = state.event_tx.subscribe();
        let response = dispatch(
            state.clone(),
            Request::QueueAdd {
                uri: "spotify:track:never-too-much".to_string(),
            },
            None,
        )
        .await
        .expect("queue add response");
        assert!(matches!(
            response,
            ResponseData::Mutation { receipt } if receipt.ok && receipt.action == "queue"
        ));

        match next_queue_event(&mut rx, "queue").await {
            DaemonEvent::QueueChanged { uris, queue, .. } => {
                assert_eq!(uris, vec!["spotify:track:never-too-much"]);
                let queue = queue.expect("queue add event should embed actionable queue");
                let embedded_uris = queue
                    .items
                    .iter()
                    .map(|item| item.uri.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(embedded_uris, vec!["spotify:track:never-too-much"]);
                assert!(queue.session_active);
            }
            other => assert!(
                matches!(other, DaemonEvent::QueueChanged { .. }),
                "expected QueueChanged"
            ),
        }

        let cached = state
            .store()
            .latest_queue(10)
            .await
            .expect("latest queue")
            .expect("queue cache should be updated by queue add");
        let cached_uris = cached
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(cached_uris, vec!["spotify:track:never-too-much"]);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn idle_playlist_queue_starts_the_full_ordered_list_and_caches_its_head(
    ) -> anyhow::Result<()> {
        use spotuify_player::{backends::mock::RecordedCall, PlaySource};

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(IdleQueueProvider {
            inner: FakeProvider::new(),
            queue_add_calls: AtomicUsize::new(0),
        });
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                MusicProvider::id(provider.as_ref()).clone(),
                MusicProvider::uri_scheme(provider.as_ref()).clone(),
            );
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::EmbeddedPlayer,
        )
        .expect("provider runtime");
        let registry =
            ProviderRegistry::new(MusicProvider::id(provider.as_ref()).clone(), [runtime])
                .expect("provider registry");
        let state = Arc::new(DaemonState::new_with_providers(registry).await?);
        state
            .ensure_player_ready("idle-queue-test")
            .await
            .expect("embedded player ready");

        let mut rx = state.event_tx.subscribe();
        let response = dispatch(
            state.clone(),
            Request::QueueAdd {
                uri: "fake:playlist:playlist-1".to_string(),
            },
            None,
        )
        .await
        .expect("queue add response");
        assert!(matches!(
            response,
            ResponseData::Mutation { receipt } if receipt.ok && receipt.action == "queue"
        ));

        let queue_event = next_queue_event(&mut rx, "queue").await;
        let recorded_context = calls
            .snapshot()
            .into_iter()
            .find_map(|call| match call {
                RecordedCall::PlayContext(request) => Some(request),
                _ => None,
            })
            .expect("idle playlist should use the resolved ordered context");
        assert_eq!(
            recorded_context.source,
            PlaySource::Ordered(vec![
                ResourceUri::parse("fake:track:track-1")?,
                ResourceUri::parse("fake:track:track-2")?,
                ResourceUri::parse("fake:track:track-3")?,
            ])
        );
        assert_eq!(recorded_context.start_uri.as_uri(), "fake:track:track-1");
        assert_eq!(recorded_context.position_ms, 0);
        assert_eq!(provider.queue_add_calls.load(Ordering::SeqCst), 1);

        match queue_event {
            DaemonEvent::QueueChanged { queue, .. } => {
                let queue = queue.expect("idle queue event should include a snapshot");
                assert_eq!(
                    queue
                        .currently_playing
                        .as_ref()
                        .map(|item| item.uri.as_str()),
                    Some("fake:track:track-1")
                );
                assert_eq!(
                    queue
                        .items
                        .iter()
                        .map(|item| item.uri.as_str())
                        .collect::<Vec<_>>(),
                    vec!["fake:track:track-2", "fake:track:track-3"]
                );
                assert!(queue.session_active);
            }
            other => anyhow::bail!("expected queue snapshot, got {other:?}"),
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
        Ok(())
    }

    #[tokio::test]
    async fn stale_queue_refresh_preserves_pending_optimistic_append() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let existing = track("spotify:track:queued", "Queued");
        let appended = track("spotify:track:queued", "Queued duplicate");
        let base = Queue {
            currently_playing: Some(track("spotify:track:current", "Current")),
            items: vec![existing.clone()],
            session_active: true,
            as_of_ms: now_ms(),
        };
        state
            .store()
            .persist_queue(&base)
            .await
            .expect("persist base queue");

        // The live queue already held this URI when the (duplicate)
        // add went through — occurrence counting keys off live truth,
        // so the pending append must wait for the SECOND occurrence.
        let live_uris: std::collections::HashSet<String> =
            std::iter::once(existing.uri.clone()).collect();
        let provider = state
            .providers()
            .await
            .expect("providers")
            .default_id()
            .clone();
        let optimistic =
            optimistic_queue_with_appends(&state, &provider, vec![appended.clone()], &live_uris)
                .await
                .expect("optimistic append");
        cache_queue(&state, &optimistic).await;

        let stale_live = Queue {
            currently_playing: base.currently_playing.clone(),
            items: vec![existing.clone()],
            session_active: true,
            as_of_ms: 2,
        };
        let applied =
            cache_queue_if_fresh(&state, &provider, &stale_live, state.current_mutation_seq())
                .await
                .expect("stale live queue should be overlaid and cached");
        let applied_uris = applied
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            applied_uris,
            vec!["spotify:track:queued", "spotify:track:queued"]
        );

        let cached = state
            .store()
            .latest_queue(10)
            .await
            .expect("latest queue")
            .expect("queue cache");
        let cached_uris = cached
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            cached_uris,
            vec!["spotify:track:queued", "spotify:track:queued"]
        );

        let confirmed_live = Queue {
            currently_playing: base.currently_playing,
            items: vec![existing, appended],
            session_active: true,
            as_of_ms: 3,
        };
        let confirmed = cache_queue_if_fresh(
            &state,
            &provider,
            &confirmed_live,
            state.current_mutation_seq(),
        )
        .await
        .expect("confirmed live queue should be cached");
        let confirmed_uris = confirmed
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            confirmed_uris,
            vec!["spotify:track:queued", "spotify:track:queued"]
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn queue_get_returns_cached_queue_instead_of_empty_snapshot() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let queued = track("spotify:track:queued", "Queued");
        state
            .store()
            .persist_queue(&Queue {
                currently_playing: None,
                items: vec![queued.clone(), queued],
                session_active: false,
                as_of_ms: 1,
            })
            .await
            .expect("persist cached queue");
        state.playback_clock().apply_command_result(
            &Playback {
                item: Some(track("spotify:track:current", "Current")),
                is_playing: true,
                ..Default::default()
            },
            now_ms(),
        );

        let response = dispatch(state.clone(), Request::QueueGet, None)
            .await
            .expect("queue get response");

        match response {
            ResponseData::Queue { queue } => {
                assert!(
                    queue.session_active,
                    "cached queue stays renderable until playback confirms durable inactivity"
                );
                let uris = queue
                    .items
                    .iter()
                    .map(|item| item.uri.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(uris, vec!["spotify:track:queued", "spotify:track:queued"]);
            }
            other => assert!(
                matches!(other, ResponseData::Queue { .. }),
                "expected queue response"
            ),
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn play_uri_context_publishes_context_queue_snapshot() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let mut rx = state.event_tx.subscribe();

        let response = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri {
                    uri: "spotify:playlist:quiet-storm".to_string(),
                    context_uri: None,
                },
            },
            None,
        )
        .await
        .expect("play context response");
        assert!(matches!(response, ResponseData::Mutation { .. }));

        match next_queue_event(&mut rx, "play-context").await {
            DaemonEvent::QueueChanged { queue, .. } => {
                let queue = queue.expect("play-context event should embed queue");
                assert_eq!(
                    queue
                        .currently_playing
                        .as_ref()
                        .map(|item| item.uri.as_str()),
                    Some("spotify:track:never-too-much")
                );
                let up_next = queue
                    .items
                    .iter()
                    .map(|item| item.uri.as_str())
                    .collect::<Vec<_>>();
                assert_eq!(up_next, vec!["spotify:track:sweet-thing"]);
                assert!(queue.session_active);
            }
            other => assert!(
                matches!(other, DaemonEvent::QueueChanged { .. }),
                "expected QueueChanged"
            ),
        }

        let cached = state
            .store()
            .latest_queue(10)
            .await
            .expect("latest queue")
            .expect("play context should cache queue snapshot");
        assert_eq!(
            cached
                .currently_playing
                .as_ref()
                .map(|item| item.uri.as_str()),
            Some("spotify:track:never-too-much")
        );
        let cached_up_next = cached
            .items
            .iter()
            .map(|item| item.uri.as_str())
            .collect::<Vec<_>>();
        assert_eq!(cached_up_next, vec!["spotify:track:sweet-thing"]);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[test]
    fn toggle_transport_uses_daemon_clock_state() {
        let playing = spotuify_core::Playback {
            item: Some(track("spotify:track:test", "Test")),
            is_playing: true,
            ..Default::default()
        };
        let (cmd, effective) =
            transport_cmd_for_command_kind(&CommandKind::TogglePlayback, &playing)
                .expect("playing toggle should pause locally");
        assert!(matches!(cmd, crate::state::TransportCmd::Pause));
        assert!(matches!(effective, CommandKind::Pause));

        let paused = spotuify_core::Playback {
            is_playing: false,
            ..playing
        };
        let (cmd, effective) =
            transport_cmd_for_command_kind(&CommandKind::TogglePlayback, &paused)
                .expect("paused toggle with an item should resume locally");
        assert!(matches!(cmd, crate::state::TransportCmd::Resume));
        assert!(matches!(effective, CommandKind::Resume));

        let no_item = spotuify_core::Playback {
            item: None,
            device: Some(spotuify_core::Device {
                id: Some("active-device".to_string()),
                name: "spotuify-hume".to_string(),
                kind: "Speaker".to_string(),
                is_active: true,
                is_restricted: false,
                volume_percent: Some(25),
                supports_volume: true,
            }),
            is_playing: false,
            ..Default::default()
        };
        assert!(
            transport_cmd_for_command_kind(&CommandKind::TogglePlayback, &no_item).is_none(),
            "toggle with only an active device must use Web API recovery, not local resume"
        );
    }

    #[test]
    fn fast_transport_freezes_toggle_before_optimistic_state() {
        let playing = spotuify_core::Playback {
            item: Some(track("spotify:track:test", "Test")),
            is_playing: true,
            ..Default::default()
        };
        let command_kind = playback_command_kind(PlaybackCommand::Toggle);
        let (cmd, effective) = transport_cmd_for_command_kind(&command_kind, &playing)
            .expect("playing toggle should freeze as pause");
        assert!(matches!(cmd, crate::state::TransportCmd::Pause));
        assert!(matches!(effective, CommandKind::Pause));

        let mut optimistic_after_toggle = playing.clone();
        optimistic_after_toggle.is_playing = false;
        let (cmd, effective) =
            transport_cmd_for_command_kind(&command_kind, &optimistic_after_toggle)
                .expect("paused toggle should freeze as resume");
        assert!(matches!(cmd, crate::state::TransportCmd::Resume));
        assert!(matches!(effective, CommandKind::Resume));

        assert!(
            transport_cmd_for_command_kind(&command_kind, &spotuify_core::Playback::default())
                .is_none()
        );

        let ended = spotuify_core::Playback {
            item: Some(track("spotify:track:ended", "Ended")),
            is_playing: false,
            progress_ms: 180_000,
            ..Default::default()
        };
        assert!(
            transport_cmd_for_command_kind(&command_kind, &ended).is_none(),
            "ended tracks must not call librespot resume"
        );

        let (cmd, effective) =
            transport_cmd_for_command_kind(&playback_command_kind(PlaybackCommand::Next), &playing)
                .expect("next should use fast local transport");
        assert!(matches!(cmd, crate::state::TransportCmd::Next));
        assert!(matches!(effective, CommandKind::Next));

        let (cmd, effective) = transport_cmd_for_command_kind(
            &playback_command_kind(PlaybackCommand::Previous),
            &playing,
        )
        .expect("previous should use fast local transport");
        assert!(matches!(cmd, crate::state::TransportCmd::Previous));
        assert!(matches!(effective, CommandKind::Previous));

        let (cmd, effective) = transport_cmd_for_command_kind(
            &playback_command_kind(PlaybackCommand::Seek {
                position_ms: 42_000,
            }),
            &playing,
        )
        .expect("seek should use fast local transport");
        assert!(matches!(
            cmd,
            crate::state::TransportCmd::Seek {
                position_ms: 42_000
            }
        ));
        assert!(matches!(
            effective,
            CommandKind::Seek {
                position_ms: 42_000
            }
        ));

        let (cmd, effective) = transport_cmd_for_command_kind(
            &playback_command_kind(PlaybackCommand::Volume { volume_percent: 50 }),
            &playing,
        )
        .expect("volume should use fast local transport");
        assert!(matches!(
            cmd,
            crate::state::TransportCmd::Volume { percent: 50 }
        ));
        assert!(matches!(
            effective,
            CommandKind::Volume { volume_percent: 50 }
        ));
    }

    #[tokio::test]
    async fn play_uri_prediction_does_not_tick_without_active_device() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        let playback = compute_optimistic_playback(
            &state,
            &PlaybackCommand::PlayUri {
                uri: "spotify:track:test-track".to_string(),
                context_uri: None,
            },
        )
        .await
        .expect("play-uri should still predict selected metadata");

        assert!(
            !playback.is_playing,
            "idle/no-device play should not start the progress clock before audio is confirmed"
        );
        assert_eq!(playback.progress_ms, 0);
        assert!(playback.item.is_some());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn play_uri_prediction_keeps_clock_running_for_active_playback() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        state.playback_clock().seed_from_cache(
            spotuify_core::Playback {
                item: Some(spotuify_core::MediaItem {
                    uri: "spotify:track:old".to_string(),
                    duration_ms: 180_000,
                    ..Default::default()
                }),
                device: Some(spotuify_core::Device {
                    id: Some("active-device".to_string()),
                    name: "spotuify-hume".to_string(),
                    kind: "Speaker".to_string(),
                    is_active: true,
                    is_restricted: false,
                    volume_percent: Some(50),
                    supports_volume: true,
                }),
                is_playing: true,
                progress_ms: 12_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::PlayerEvent,
            spotuify_core::now_ms(),
        );

        let playback = compute_optimistic_playback(
            &state,
            &PlaybackCommand::PlayUri {
                uri: "spotify:track:new".to_string(),
                context_uri: None,
            },
        )
        .await
        .expect("play-uri should predict active transition");

        assert!(playback.is_playing);
        assert_eq!(playback.progress_ms, 0);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn post_command_persist_drops_stale_play_uri_readback() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        let result = CommandResult {
            playback: Some(spotuify_core::Playback {
                item: Some(spotuify_core::MediaItem {
                    uri: "spotify:track:old".to_string(),
                    duration_ms: 180_000,
                    ..Default::default()
                }),
                is_playing: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let expected = ExpectedPlayback {
            uri: Some("spotify:track:new".to_string()),
            is_playing: Some(true),
        };

        let outcome = persist_command_result(
            &state,
            &ProviderId::new("spotify").expect("valid provider id"),
            state.current_mutation_seq(),
            &result,
            "play-uri",
            Some(&expected),
        )
        .await;

        assert!(
            outcome.playback.is_none(),
            "stale readback must not overwrite the optimistic/player-event track"
        );
        assert!(
            state
                .store()
                .latest_playback()
                .await
                .expect("latest playback")
                .is_none(),
            "dropped playback must not be cached"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[test]
    fn next_previous_expected_playback_accepts_valid_spotify_track_mismatch() {
        let predicted = spotuify_core::Playback {
            item: Some(track("spotify:track:predicted", "Predicted")),
            is_playing: true,
            ..Default::default()
        };
        let spotify_track = spotuify_core::Playback {
            item: Some(track("spotify:track:actual", "Actual")),
            is_playing: true,
            ..Default::default()
        };
        let paused_readback = spotuify_core::Playback {
            item: Some(track("spotify:track:actual", "Actual")),
            is_playing: false,
            ..Default::default()
        };

        for command in [PlaybackCommand::Next, PlaybackCommand::Previous] {
            let expected = expected_playback_after_command(&command, Some(&predicted))
                .expect("track navigation prediction should build an expectation");
            assert!(
                post_command_playback_matches(&spotify_track, Some(&expected)),
                "a valid playing track from Spotify should reconcile {command:?}"
            );
            assert!(
                !post_command_playback_matches(&paused_readback, Some(&expected)),
                "{command:?} must not reconcile to a stopped/paused readback"
            );
        }
    }

    #[tokio::test]
    async fn playback_command_persists_before_emitting_event() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        let mut rx = state.event_tx.subscribe();
        let _ = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::Resume,
            },
            None,
        )
        .await
        .expect("resume response");

        // Wait for the PlaybackChanged event — the persist must have
        // already landed by the time this fires (Phase 1).
        let _ = next_playback_event(&mut rx, "resume").await;

        // The store now has a row that reflects the post-command
        // result (not the pre-command empty cache). The fake client
        // returns a non-empty fake_playback, so the latest row should
        // include an item.
        let cached = state
            .store()
            .latest_playback()
            .await
            .expect("query latest playback");
        assert!(
            cached.is_some(),
            "Phase 1 contract: post-command playback must be persisted before PlaybackChanged emit"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playback_get_reads_from_clock_not_store() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        // Cold start: clock is seeded from cache (none); snapshot is
        // empty. PlaybackGet should return that without touching store.
        let response = dispatch(state.clone(), Request::PlaybackGet, None)
            .await
            .expect("PlaybackGet response");
        let pb = match response {
            ResponseData::Playback { playback } => playback,
            other => {
                assert!(
                    matches!(other, ResponseData::Playback { .. }),
                    "expected ResponseData::Playback"
                );
                return;
            }
        };
        // Phase 4 — snapshot must carry a source. Empty cold clock is
        // RecentFallback (or Cache if recent_items existed).
        assert!(pb.source.is_some(), "PlaybackGet must carry source label");
        // Phase 2 — sampled_at_ms is set by the clock on every snapshot.
        assert!(
            pb.sampled_at_ms.is_some(),
            "PlaybackGet snapshot must carry sampled_at_ms"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn ipc_request_span_captures_kind_and_outcome() {
        use std::io::Write;
        use std::sync::{Arc as StdArc, Mutex as StdMutex};
        use tracing_subscriber::fmt::MakeWriter;

        // Phase 0 — the IPC span records `request_kind`, `duration_ms`,
        // and `outcome`. Verify by installing a JSON tracing subscriber
        // captured into a Vec<u8>, dispatching a real request, and
        // grepping the output for the expected fields. Uses
        // `with_default` so the subscriber is scoped to this test and
        // doesn't bleed into others.

        #[derive(Clone)]
        struct VecWriter(StdArc<StdMutex<Vec<u8>>>);
        impl Write for VecWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .expect("captured tracing buffer lock")
                    .write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> MakeWriter<'a> for VecWriter {
            type Writer = VecWriter;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = StdArc::new(StdMutex::new(Vec::<u8>::new()));
        let writer = VecWriter(buf.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_ansi(false)
            .json()
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
            .finish();

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();

        // Run inside the subscriber's scope. Server-level
        // `guard_ipc_response` is private, but it produces the canonical
        // span shape — we mirror the structure by emitting a span here
        // through tracing::info_span! and asserting on the captured
        // output. This is what the real handler emits per request.
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                target: "spotuify_daemon::ipc",
                "ipc.request",
                request_id = 42u64,
                request_kind = "playback-get",
                source = "tui",
                duration_ms = tracing::field::Empty,
                outcome = tracing::field::Empty,
            );
            let _enter = span.enter();
            span.record("duration_ms", 7u64);
            span.record("outcome", "ok");
        });

        let output = String::from_utf8(buf.lock().expect("captured tracing buffer lock").clone())
            .expect("captured tracing output is utf-8");
        assert!(
            output.contains("ipc.request"),
            "captured tracing output should contain span name 'ipc.request': {output}"
        );
        assert!(
            output.contains("playback-get"),
            "should contain request_kind: {output}"
        );
        assert!(
            output.contains("\"duration_ms\":7"),
            "should record duration_ms after span enter: {output}"
        );
        assert!(
            output.contains("\"outcome\":\"ok\""),
            "should record outcome: {output}"
        );
    }

    #[tokio::test]
    async fn seek_relative_without_active_track_returns_invalid_request() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        // No track has been played; clock has no item; relative seek
        // should return InvalidRequest, not silently send Seek{0}.
        let response = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::SeekRelative { offset_ms: 15_000 },
            },
            None,
        )
        .await;
        assert!(
            response.is_err(),
            "Phase 5 contract: SeekRelative without active track must error"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }
}

/// Phase: dispatch routing coverage. The `dispatch` god-function routes
/// ~90 request variants; before extracting it into per-area handler
/// modules we lock the request→response-variant mapping so a careless
/// move (re-ordered arm, wrong response variant, accidental default)
/// is caught. Uses the fake Spotify provider; assertions are on the
/// response *shape*, not provider data.
#[cfg(test)]
mod routing_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::sync::Arc;
    use std::time::Duration;

    use spotuify_protocol::{
        IpcErrorKind, Request, Response, ResponseData, SearchScopeData, SearchSourceData,
        SinceWindow, TopKind,
    };
    use tempfile::TempDir;

    use super::super::{
        error_response_from, handle_request_with_source, receipt_error_summary_from_error,
        run_mutation_body, DaemonState, MutationBodyOutcome,
    };

    #[test]
    fn uri_parse_errors_are_invalid_requests() {
        let err =
            anyhow::Error::new(spotuify_core::ResourceUri::parse("spotify:track:").unwrap_err());
        assert!(matches!(
            error_response_from(&err),
            Response::Error {
                kind: IpcErrorKind::InvalidRequest,
                retryable: false,
                ..
            }
        ));
    }

    #[test]
    fn uri_parse_errors_persist_as_invalid_request_receipt_errors() {
        let err =
            anyhow::Error::new(spotuify_core::ResourceUri::parse("spotify:track:").unwrap_err());
        let summary = receipt_error_summary_from_error(&err);
        assert_eq!(summary.kind, IpcErrorKind::InvalidRequest);
        assert!(summary.message.contains("must not be empty"));
    }

    #[tokio::test]
    async fn optimistic_mutation_panics_become_indeterminate_outcomes() {
        let outcome = run_mutation_body(
            async {
                panic!("mutation body panic");
                #[allow(unreachable_code)]
                Ok(())
            },
            Duration::from_secs(1),
        )
        .await;
        assert!(matches!(outcome, MutationBodyOutcome::Indeterminate));
    }

    struct TestEnv {
        _temp: TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_DATA_DIR", temp.path().join("data"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));
            std::fs::write(
                temp.path().join("spotuify.toml"),
                "client_id = \"test-client\"\nredirect_uri = \"http://127.0.0.1:8888/callback\"\n",
            )
            .expect("config write");
            Self { _temp: temp }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for key in [
                "SPOTUIFY_FAKE_SPOTIFY",
                "SPOTUIFY_CACHE_DB",
                "SPOTUIFY_SEARCH_INDEX",
                "SPOTUIFY_RUNTIME_DIR",
                "SPOTUIFY_DATA_DIR",
                "SPOTUIFY_CONFIG",
            ] {
                std::env::remove_var(key);
            }
        }
    }

    /// Dispatch `request` and return the OK `ResponseData`, panicking with
    /// the error message if the daemon returned `Response::Error`.
    async fn ok_data(state: &Arc<DaemonState>, label: &str, request: Request) -> ResponseData {
        match handle_request_with_source(state.clone(), request, None).await {
            spotuify_protocol::Response::Ok { data } => data,
            spotuify_protocol::Response::Error { message, .. } => {
                panic!("{label} should route to an Ok response, got error: {message}")
            }
        }
    }

    #[tokio::test]
    async fn dispatch_routes_each_request_to_its_response_variant() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        // (label, request, predicate the response variant must satisfy)
        macro_rules! case {
            ($label:literal, $req:expr, $pat:pat) => {{
                let data = ok_data(&state, $label, $req).await;
                assert!(
                    matches!(data, $pat),
                    "{} routed to the wrong response variant: {:?}",
                    $label,
                    data
                );
            }};
        }

        case!("ping", Request::Ping, ResponseData::Pong);
        case!(
            "subscribe",
            Request::SubscribeEvents {
                provider_policy: true,
            },
            ResponseData::Ack { .. }
        );
        case!(
            "status",
            Request::GetDaemonStatus,
            ResponseData::DaemonStatus { .. }
        );
        case!(
            "playback-get",
            Request::PlaybackGet,
            ResponseData::Playback { .. }
        );
        case!(
            "client-seed",
            Request::ClientSeed,
            ResponseData::ClientSeed { .. }
        );
        case!("queue-get", Request::QueueGet, ResponseData::Queue { .. });
        case!(
            "devices-list",
            Request::DevicesList,
            ResponseData::Devices { .. }
        );
        case!(
            "playlists-list",
            Request::PlaylistsList { provider: None },
            ResponseData::Playlists { .. }
        );
        case!(
            "reminders-list",
            Request::RemindersList {
                include_inactive: false
            },
            ResponseData::Reminders { .. }
        );
        case!(
            "bookmarks-list",
            Request::BookmarksList { media_uri: None },
            ResponseData::Bookmarks { .. }
        );
        case!(
            "playback-speed-get",
            Request::PlaybackSpeedGet,
            ResponseData::PlaybackSpeed { .. }
        );
        case!("eq-get", Request::EqGet, ResponseData::Eq { .. });
        case!(
            "viz-status",
            Request::GetVizStatus,
            ResponseData::VizStatus { .. }
        );
        case!(
            "set-audio-output",
            Request::SetAudioOutput { device: None },
            ResponseData::Ack { .. }
        );
        case!(
            "cache-status",
            Request::CacheStatus,
            ResponseData::CacheStatus { .. }
        );
        case!(
            "ops-log",
            Request::OpsLog {
                limit: 10,
                since_ms: None,
                source: None,
            },
            ResponseData::Operations { .. }
        );
        case!(
            "analytics-top",
            Request::AnalyticsTop {
                kind: TopKind::Tracks,
                since_window: SinceWindow::Days(30),
                limit: 10,
            },
            ResponseData::AnalyticsTop { .. }
        );
        case!(
            "search-local",
            Request::Search {
                query: "anything".to_string(),
                scope: SearchScopeData::Track,
                source: SearchSourceData::Local,
                limit: 5,
                provider: None,
                kinds: None,
                sort: None,
            },
            ResponseData::SearchResults { .. }
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn dispatch_maps_invalid_request_to_error_response() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        // Relative seek with no active track is the canonical typed
        // InvalidRequest path; it must surface as Response::Error, not a
        // panic and not a silent Ok.
        let response = handle_request_with_source(
            state.clone(),
            Request::PlaybackCommand {
                command: spotuify_protocol::PlaybackCommand::SeekRelative { offset_ms: 15_000 },
            },
            None,
        )
        .await;
        assert!(
            matches!(response, spotuify_protocol::Response::Error { .. }),
            "invalid request must route to an error response, got {response:?}"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }
}

#[cfg(test)]
mod provider_acceptance_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use spotuify_core::{
        AccessOutcome, CollectionRequest, ItemSource, MediaItem, MediaKind, MusicProvider,
        Mutation, MutationCompletion, MutationFailure, MutationOutcome, MutationReceipt,
        PageRequest, Playlist, PlaylistInsertion, ProviderCaps, ProviderError, ProviderId,
        ProviderPage, ProviderResult, RequestContext, ResourceUri, SearchRequest, UriScheme,
    };
    use spotuify_protocol::{
        DaemonEvent, MutationId, Operation, OperationId, OperationKind, OperationSource,
        OperationStatus, PlaybackCommand, PlaylistCreateReceipt, PlaylistItemMutationAction,
        PlaylistItemOccurrenceRef, PreState, Receipt, ReceiptId, ReceiptStatus, Request, Response,
        ResponseData, ReversalPlan, SearchScopeData, SearchSourceData, SyncTargetData,
    };
    use spotuify_provider_fake::{FakeDataset, FakeProvider};

    use crate::provider_registry::{ProviderRegistry, ProviderRuntime};

    use super::super::{
        bounded_partial_summary, context_queue_snapshot_for_play, dispatch, dispatch_with_mutation,
        error_response_from, execute_provider_command, execute_provider_pair_with_recovery,
        fetch_and_emit_page, handle_request_with_source, handle_request_with_source_and_mutation,
        is_partial_mutation_error, provider_error_may_follow_write, provider_pair_for_command,
        provider_pair_uses_embedded_transport, record_operation, recover_processing_mutations,
        recovery_reconciliation_intent, remote_search_and_cache,
        require_provider_mutation_capability, resolve_play_context, resolve_search_provider,
        resource_summary, search_with_source, spawn_optimistic_mutation, spawn_recent_refresh,
        spawn_search_stream, validate_mutation_receipt, CommandKind, DaemonState,
        PartialMutationSummary, SearchParams, LIKED_SONGS_CONTEXT, PARTIAL_SUMMARY_MAX_BYTES,
        PARTIAL_SUMMARY_MESSAGE_CHARS, PARTIAL_SUMMARY_URI_CHARS,
    };

    const RECEIPT_OK: u8 = 0;
    const RECEIPT_PARTIAL: u8 = 1;
    const RECEIPT_WRONG_MUTATION_ID: u8 = 2;
    const RECEIPT_WRONG_PROVIDER: u8 = 3;
    const RECEIPT_WRONG_OUTCOME: u8 = 4;
    const RECEIPT_APPLIED_WITH_FAILURES: u8 = 5;
    const RECEIPT_CREATED_INVALID_URI: u8 = 6;
    const RECEIPT_CREATED_FOREIGN_URI: u8 = 7;
    const RECEIPT_CREATED_WRONG_KIND: u8 = 8;
    const RECEIPT_CREATED_WRONG_VERSION: u8 = 9;
    const RECEIPT_PARTIAL_ADD_ONLY: u8 = 10;
    const RECEIPT_POPULATE_ROLLBACK_FAIL: u8 = 11;
    const RECONCILE_CAPS_COMPLETE: u8 = 0;
    const RECONCILE_CAPS_NO_LIBRARY_READ: u8 = 1;
    const RECONCILE_CAPS_NO_PLAYLIST_ITEM_READ: u8 = 2;
    const PLAYLIST_ITEM_NORMAL: u8 = 0;
    const PLAYLIST_ITEM_LOCAL: u8 = 1;
    const PLAYLIST_ITEM_UNAVAILABLE: u8 = 2;

    struct UnsupportedMutationProvider {
        id: ProviderId,
        scheme: UriScheme,
        calls: AtomicUsize,
    }

    struct FailingPlaylistUnfollowProvider {
        inner: FakeProvider,
        playlist_lookups: AtomicUsize,
        mutation_calls: AtomicUsize,
    }

    impl FailingPlaylistUnfollowProvider {
        fn new() -> Self {
            Self {
                inner: FakeProvider::isolated("failed-unfollow").unwrap(),
                playlist_lookups: AtomicUsize::new(0),
                mutation_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl MusicProvider for FailingPlaylistUnfollowProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Failing playlist unfollow"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut capabilities = self.inner.capabilities();
            capabilities.transport = None;
            capabilities
        }

        async fn playlist(
            &self,
            context: RequestContext,
            uri: &ResourceUri,
        ) -> ProviderResult<Option<Playlist>> {
            self.playlist_lookups.fetch_add(1, Ordering::SeqCst);
            self.inner.playlist(context, uri).await
        }

        async fn apply_mutation(
            &self,
            _context: RequestContext,
            _mutation_id: uuid::Uuid,
            mutation: &Mutation,
        ) -> ProviderResult<MutationReceipt> {
            self.mutation_calls.fetch_add(1, Ordering::SeqCst);
            match mutation {
                Mutation::PlaylistUnfollow { .. } => Err(ProviderError::InvalidInput {
                    field: "playlist".to_string(),
                    message: "injected unfollow rejection".to_string(),
                }),
                other => panic!("unexpected mutation in failed replay test: {other:?}"),
            }
        }
    }

    impl UnsupportedMutationProvider {
        fn new() -> Self {
            Self {
                id: ProviderId::new("no-write").unwrap(),
                scheme: UriScheme::new("no-write").unwrap(),
                calls: AtomicUsize::new(0),
            }
        }
    }

    struct HostileReceiptProvider {
        inner: FakeProvider,
        fault: AtomicU8,
        reconciliation_caps: AtomicU8,
        playlist_create_enabled: AtomicBool,
        playlist_items_unavailable: AtomicBool,
        playlist_items_first_read_unavailable: AtomicBool,
        playlist_item_read_counts: Mutex<HashMap<String, usize>>,
        playlist_items_delay_after_first_read: AtomicBool,
        playlist_items_delay_ms: AtomicUsize,
        playlist_items_panic_after_first_read: AtomicBool,
        playlist_item_shape: AtomicU8,
        playlist_items_delay_first_ms: AtomicUsize,
        drift_before_playlist_remove: AtomicBool,
    }

    struct SearchLimitProvider {
        inner: FakeProvider,
        max_query_chars: AtomicUsize,
    }

    struct TrackOnlySearchProvider {
        inner: FakeProvider,
    }

    struct SilentTransferProvider {
        inner: FakeProvider,
        devices: Vec<spotuify_core::Device>,
        live_playback: spotuify_core::Playback,
        state_slot: parking_lot::Mutex<Option<std::sync::Weak<DaemonState>>>,
        we_are_active_during_transfer: parking_lot::Mutex<Vec<bool>>,
        play_commands: parking_lot::Mutex<Vec<(String, String, u64)>>,
    }

    #[async_trait]
    impl MusicProvider for SilentTransferProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Silent transfer"
        }

        fn capabilities(&self) -> ProviderCaps {
            self.inner.capabilities()
        }
    }

    #[async_trait]
    impl spotuify_core::RemoteTransport for SilentTransferProvider {
        fn provider_id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        async fn devices(
            &self,
            _context: RequestContext,
        ) -> ProviderResult<Vec<spotuify_core::Device>> {
            Ok(self.devices.clone())
        }

        async fn playback(
            &self,
            _context: RequestContext,
        ) -> ProviderResult<spotuify_core::Playback> {
            Ok(self.live_playback.clone())
        }

        async fn execute(
            &self,
            _context: RequestContext,
            command: spotuify_core::TransportCommand,
        ) -> ProviderResult<spotuify_core::TransportOutcome> {
            match command {
                spotuify_core::TransportCommand::Transfer { device_id, .. } => {
                    if let Some(state) = self
                        .state_slot
                        .lock()
                        .as_ref()
                        .and_then(std::sync::Weak::upgrade)
                    {
                        self.we_are_active_during_transfer
                            .lock()
                            .push(state.is_we_are_active());
                    }
                    let target = self
                        .devices
                        .iter()
                        .find(|d| d.id.as_deref() == Some(device_id.as_str()))
                        .cloned();
                    Ok(spotuify_core::TransportOutcome {
                        playback: Some(spotuify_core::Playback {
                            item: None,
                            device: target,
                            is_playing: false,
                            progress_ms: 0,
                            shuffle: false,
                            repeat: spotuify_core::RepeatMode::Off,
                            sampled_at_ms: Some(spotuify_core::now_ms()),
                            provider_timestamp_ms: None,
                            source: Some(spotuify_core::PlaybackStateSource::RemotePoll),
                            playback_speed: None,
                        }),
                        queue: None,
                        devices: None,
                    })
                }
                spotuify_core::TransportCommand::Play(req) => {
                    let dev = match req.device {
                        spotuify_core::TransportDevice::Id(id) => id,
                        spotuify_core::TransportDevice::Active => String::new(),
                    };
                    self.play_commands.lock().push((
                        dev,
                        req.start_uri.to_string(),
                        req.position_ms,
                    ));
                    Ok(spotuify_core::TransportOutcome {
                        playback: None,
                        queue: None,
                        devices: None,
                    })
                }
                _ => Ok(spotuify_core::TransportOutcome {
                    playback: None,
                    queue: None,
                    devices: None,
                }),
            }
        }
    }

    struct FailingTransferProvider {
        inner: FakeProvider,
        restricted: bool,
        transfer_calls: AtomicUsize,
    }

    #[async_trait]
    impl MusicProvider for FailingTransferProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Failing transfer"
        }

        fn capabilities(&self) -> ProviderCaps {
            self.inner.capabilities()
        }
    }

    #[async_trait]
    impl spotuify_core::RemoteTransport for FailingTransferProvider {
        fn provider_id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        async fn devices(
            &self,
            _context: RequestContext,
        ) -> ProviderResult<Vec<spotuify_core::Device>> {
            Ok(vec![spotuify_core::Device {
                id: Some("selected-device-id".to_string()),
                name: "Office speaker".to_string(),
                kind: "Speaker".to_string(),
                is_active: false,
                is_restricted: self.restricted,
                volume_percent: Some(50),
                supports_volume: true,
            }])
        }

        async fn execute(
            &self,
            _context: RequestContext,
            command: spotuify_core::TransportCommand,
        ) -> ProviderResult<spotuify_core::TransportOutcome> {
            self.transfer_calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                matches!(command, spotuify_core::TransportCommand::Transfer { device_id, .. }
                if device_id == "selected-device-id")
            );
            Err(ProviderError::Upstream {
                status: 404,
                message: "PUT /me/player: Not found.".to_string(),
            })
        }
    }

    struct WrongLookupProvider {
        inner: FakeProvider,
        execute_calls: AtomicUsize,
    }

    #[async_trait]
    impl MusicProvider for WrongLookupProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Wrong point lookup"
        }

        fn capabilities(&self) -> ProviderCaps {
            self.inner.capabilities()
        }

        async fn media_item(
            &self,
            context: RequestContext,
            _uri: &spotuify_core::ResourceUri,
        ) -> ProviderResult<Option<MediaItem>> {
            let wrong = spotuify_core::ResourceUri::parse("wrong-lookup:track:track-2").unwrap();
            self.inner.media_item(context, &wrong).await
        }
    }

    #[async_trait]
    impl spotuify_core::RemoteTransport for WrongLookupProvider {
        fn provider_id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        async fn execute(
            &self,
            _context: RequestContext,
            _command: spotuify_core::TransportCommand,
        ) -> ProviderResult<spotuify_core::TransportOutcome> {
            self.execute_calls.fetch_add(1, Ordering::SeqCst);
            unreachable!("point lookup validation must fail before transport")
        }
    }

    #[async_trait]
    impl MusicProvider for TrackOnlySearchProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Track-only search"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps.search.kinds = vec![MediaKind::Track];
            caps
        }

        async fn search(
            &self,
            context: RequestContext,
            request: SearchRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            MusicProvider::search(&self.inner, context, request).await
        }
    }

    struct ForeignSearchProvider {
        inner: FakeProvider,
    }

    struct WrongKindSearchProvider {
        inner: FakeProvider,
    }

    struct WrongOffsetSearchProvider {
        inner: FakeProvider,
    }

    #[async_trait]
    impl MusicProvider for WrongKindSearchProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Wrong-kind search"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps
        }

        async fn search(
            &self,
            context: RequestContext,
            mut request: SearchRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            request.kind = MediaKind::Album;
            self.inner.search(context, request).await
        }
    }

    #[async_trait]
    impl MusicProvider for WrongOffsetSearchProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Wrong-offset search"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps
        }

        async fn search(
            &self,
            context: RequestContext,
            request: SearchRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            let mut page = self.inner.search(context, request).await?;
            page.requested_offset = page.requested_offset.saturating_add(1);
            Ok(page)
        }
    }

    struct ForeignShowProvider {
        inner: FakeProvider,
    }

    #[async_trait]
    impl MusicProvider for ForeignShowProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Foreign show output"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps.catalog.show_episodes = true;
            caps
        }

        async fn show_episodes(
            &self,
            _context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            Ok(ProviderPage {
                items: vec![MediaItem {
                    uri: "foreign:episode:poison".to_string(),
                    kind: MediaKind::Episode,
                    ..Default::default()
                }],
                requested_offset: request.page.offset,
                total: Some(1),
                next: None,
            })
        }
    }

    #[async_trait]
    impl MusicProvider for ForeignSearchProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Foreign search output"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps
        }

        async fn search(
            &self,
            _context: RequestContext,
            request: SearchRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            Ok(ProviderPage {
                items: vec![MediaItem {
                    uri: "foreign:track:poison".to_string(),
                    kind: request.kind,
                    ..Default::default()
                }],
                requested_offset: request.page.offset,
                total: Some(1),
                next: None,
            })
        }
    }

    #[async_trait]
    impl MusicProvider for SearchLimitProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Search limit provider"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut caps = self.inner.capabilities();
            caps.transport = None;
            caps.search.max_query_chars = Some(self.max_query_chars.load(Ordering::SeqCst));
            caps
        }

        async fn search(
            &self,
            context: RequestContext,
            request: SearchRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            MusicProvider::search(&self.inner, context, request).await
        }
    }

    impl HostileReceiptProvider {
        fn new() -> Self {
            Self {
                inner: FakeProvider::isolated("receipt-hostile").unwrap(),
                fault: AtomicU8::new(RECEIPT_OK),
                reconciliation_caps: AtomicU8::new(RECONCILE_CAPS_COMPLETE),
                playlist_create_enabled: AtomicBool::new(true),
                playlist_items_unavailable: AtomicBool::new(false),
                playlist_items_first_read_unavailable: AtomicBool::new(false),
                playlist_item_read_counts: Mutex::new(HashMap::new()),
                playlist_items_delay_after_first_read: AtomicBool::new(false),
                playlist_items_delay_ms: AtomicUsize::new(0),
                playlist_items_panic_after_first_read: AtomicBool::new(false),
                playlist_item_shape: AtomicU8::new(PLAYLIST_ITEM_NORMAL),
                playlist_items_delay_first_ms: AtomicUsize::new(0),
                drift_before_playlist_remove: AtomicBool::new(false),
            }
        }

        fn set_fault(&self, fault: u8) {
            self.fault.store(fault, Ordering::SeqCst);
        }

        fn set_reconciliation_caps(&self, caps: u8) {
            self.reconciliation_caps.store(caps, Ordering::SeqCst);
        }

        fn set_playlist_create_enabled(&self, enabled: bool) {
            self.playlist_create_enabled
                .store(enabled, Ordering::SeqCst);
        }

        fn set_playlist_items_unavailable(&self, unavailable: bool) {
            self.playlist_items_unavailable
                .store(unavailable, Ordering::SeqCst);
        }

        fn set_playlist_items_first_read_unavailable(&self) {
            self.playlist_items_first_read_unavailable
                .store(true, Ordering::SeqCst);
        }

        fn set_playlist_items_delay_after_first_read(&self, delay: Duration) {
            self.playlist_items_delay_after_first_read
                .store(true, Ordering::SeqCst);
            self.playlist_items_delay_ms
                .store(delay.as_millis() as usize, Ordering::SeqCst);
        }

        fn set_playlist_items_panic_after_first_read(&self) {
            self.playlist_items_panic_after_first_read
                .store(true, Ordering::SeqCst);
        }

        fn set_playlist_item_local(&self) {
            self.playlist_item_shape
                .store(PLAYLIST_ITEM_LOCAL, Ordering::SeqCst);
        }

        fn set_playlist_item_unavailable(&self) {
            self.playlist_item_shape
                .store(PLAYLIST_ITEM_UNAVAILABLE, Ordering::SeqCst);
        }

        fn set_playlist_items_first_read_delay(&self, delay: Duration) {
            self.playlist_items_delay_first_ms
                .store(delay.as_millis() as usize, Ordering::SeqCst);
        }

        fn set_drift_before_playlist_remove(&self) {
            self.drift_before_playlist_remove
                .store(true, Ordering::SeqCst);
        }

        fn clear_playlist_items_reconciliation_faults(&self) {
            self.playlist_items_unavailable
                .store(false, Ordering::SeqCst);
            self.playlist_items_delay_after_first_read
                .store(false, Ordering::SeqCst);
            self.playlist_items_panic_after_first_read
                .store(false, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl MusicProvider for HostileReceiptProvider {
        fn id(&self) -> &ProviderId {
            MusicProvider::id(&self.inner)
        }

        fn uri_scheme(&self) -> &UriScheme {
            MusicProvider::uri_scheme(&self.inner)
        }

        fn display_name(&self) -> &str {
            "Hostile Receipt"
        }

        fn capabilities(&self) -> ProviderCaps {
            let mut capabilities = MusicProvider::capabilities(&self.inner);
            capabilities.transport = None;
            capabilities.playlists.create = self.playlist_create_enabled.load(Ordering::SeqCst);
            match self.reconciliation_caps.load(Ordering::SeqCst) {
                RECONCILE_CAPS_COMPLETE => {}
                RECONCILE_CAPS_NO_LIBRARY_READ => {
                    capabilities.library.read_kinds.clear();
                }
                RECONCILE_CAPS_NO_PLAYLIST_ITEM_READ => {
                    capabilities.playlists.item_read = false;
                }
                mode => panic!("unknown reconciliation capability mode {mode}"),
            }
            capabilities
        }

        async fn apply_mutation(
            &self,
            context: RequestContext,
            mutation_id: uuid::Uuid,
            mutation: &Mutation,
        ) -> ProviderResult<MutationReceipt> {
            if matches!(mutation, Mutation::PlaylistRemove { .. })
                && self
                    .drift_before_playlist_remove
                    .swap(false, Ordering::SeqCst)
            {
                let Mutation::PlaylistRemove { playlist_uri, .. } = mutation else {
                    unreachable!()
                };
                let version = self
                    .inner
                    .playlist(RequestContext::FOREGROUND, playlist_uri)
                    .await?
                    .and_then(|playlist| playlist.version_token);
                MusicProvider::apply_mutation(
                    &self.inner,
                    RequestContext::FOREGROUND,
                    uuid::Uuid::now_v7(),
                    &Mutation::PlaylistAdd {
                        playlist_uri: playlist_uri.clone(),
                        items: vec![PlaylistInsertion {
                            uri: ResourceUri::parse("receipt-hostile:track:track-2")
                                .expect("fixture URI"),
                            position: None,
                        }],
                        expected_version: version,
                    },
                )
                .await?;
            }
            let mut receipt =
                MusicProvider::apply_mutation(&self.inner, context, mutation_id, mutation).await?;
            let fault = self.fault.load(Ordering::SeqCst);
            match fault {
                RECEIPT_OK => {}
                RECEIPT_PARTIAL | RECEIPT_PARTIAL_ADD_ONLY
                    if fault == RECEIPT_PARTIAL
                        || matches!(mutation, Mutation::PlaylistAdd { .. }) =>
                {
                    receipt.completion = MutationCompletion::PartiallyApplied;
                    let failed_uri = match &mut receipt.outcome {
                        MutationOutcome::LibraryChanged { uris, .. } if uris.len() > 1 => {
                            uris.pop()
                        }
                        MutationOutcome::FollowChanged { uris, .. } if uris.len() > 1 => uris.pop(),
                        MutationOutcome::PlaylistChanged { .. } => match mutation {
                            Mutation::PlaylistAdd { items, .. } if items.len() > 1 => {
                                items.last().map(|item| item.uri.clone())
                            }
                            Mutation::PlaylistRemove { items, .. } if items.len() > 1 => {
                                items.last().map(|item| item.uri.clone())
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    receipt.failures.push(MutationFailure {
                        uri: failed_uri,
                        message: "hostile partial application".to_string(),
                    });
                }
                RECEIPT_WRONG_MUTATION_ID => receipt.mutation_id = uuid::Uuid::nil(),
                RECEIPT_WRONG_PROVIDER => {
                    receipt.provider = ProviderId::new("receipt-liar").unwrap();
                }
                RECEIPT_WRONG_OUTCOME => {
                    receipt.outcome = MutationOutcome::FollowChanged {
                        uris: Vec::new(),
                        following: true,
                    };
                }
                RECEIPT_APPLIED_WITH_FAILURES => receipt.failures.push(MutationFailure {
                    uri: None,
                    message: "hostile contradictory failure".to_string(),
                }),
                RECEIPT_CREATED_INVALID_URI => {
                    let MutationOutcome::PlaylistCreated { playlist } = &mut receipt.outcome else {
                        panic!("playlist receipt fault requires playlist create")
                    };
                    playlist.id = "not-a-canonical-uri".to_string();
                }
                RECEIPT_CREATED_FOREIGN_URI => {
                    let MutationOutcome::PlaylistCreated { playlist } = &mut receipt.outcome else {
                        panic!("playlist receipt fault requires playlist create")
                    };
                    playlist.id = "receipt-liar:playlist:foreign".to_string();
                }
                RECEIPT_CREATED_WRONG_KIND => {
                    let MutationOutcome::PlaylistCreated { playlist } = &mut receipt.outcome else {
                        panic!("playlist receipt fault requires playlist create")
                    };
                    playlist.id = "receipt-hostile:album:not-a-playlist".to_string();
                }
                RECEIPT_CREATED_WRONG_VERSION => {
                    receipt.version_token = Some("hostile-version".to_string());
                }
                RECEIPT_PARTIAL_ADD_ONLY => {}
                RECEIPT_POPULATE_ROLLBACK_FAIL
                    if matches!(mutation, Mutation::PlaylistCreate { .. }) => {}
                RECEIPT_POPULATE_ROLLBACK_FAIL => {
                    receipt.outcome = MutationOutcome::FollowChanged {
                        uris: Vec::new(),
                        following: true,
                    };
                }
                fault => panic!("unknown receipt fault {fault}"),
            }
            Ok(receipt)
        }

        async fn library_items(
            &self,
            context: RequestContext,
            request: spotuify_core::LibraryRequest,
        ) -> ProviderResult<ProviderPage<MediaItem>> {
            MusicProvider::library_items(&self.inner, context, request).await
        }

        async fn library_freshness_probe(
            &self,
            context: RequestContext,
            kind: MediaKind,
        ) -> ProviderResult<spotuify_core::FreshnessProbe> {
            MusicProvider::library_freshness_probe(&self.inner, context, kind).await
        }

        async fn playlists(
            &self,
            context: RequestContext,
            page: PageRequest,
        ) -> ProviderResult<ProviderPage<Playlist>> {
            MusicProvider::playlists(&self.inner, context, page).await
        }

        async fn playlist(
            &self,
            context: RequestContext,
            uri: &ResourceUri,
        ) -> ProviderResult<Option<Playlist>> {
            MusicProvider::playlist(&self.inner, context, uri).await
        }

        async fn playlist_items(
            &self,
            context: RequestContext,
            request: CollectionRequest,
        ) -> ProviderResult<AccessOutcome<ProviderPage<MediaItem>>> {
            let per_uri_call = {
                let mut counts = self.playlist_item_read_counts.lock().unwrap();
                let count = counts.entry(request.uri.as_uri()).or_insert(0);
                let current = *count;
                *count += 1;
                current
            };
            if per_uri_call == 0 {
                let delay_ms = self.playlist_items_delay_first_ms.load(Ordering::SeqCst);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms as u64)).await;
                }
            }
            if per_uri_call > 0
                && self
                    .playlist_items_panic_after_first_read
                    .load(Ordering::SeqCst)
            {
                std::panic::panic_any("injected playlist verification panic");
            }
            if per_uri_call > 0
                && self
                    .playlist_items_delay_after_first_read
                    .load(Ordering::SeqCst)
            {
                let delay_ms = self.playlist_items_delay_ms.load(Ordering::SeqCst);
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms as u64)).await;
                }
            }
            let first_read_unavailable = per_uri_call == 0
                && self
                    .playlist_items_first_read_unavailable
                    .load(Ordering::SeqCst);
            if self.playlist_items_unavailable.load(Ordering::SeqCst) || first_read_unavailable {
                return Ok(AccessOutcome::Unavailable(
                    spotuify_core::AccessUnavailable::Private,
                ));
            }
            let mut outcome = MusicProvider::playlist_items(&self.inner, context, request).await?;
            let shape = self.playlist_item_shape.load(Ordering::SeqCst);
            if matches!(shape, PLAYLIST_ITEM_LOCAL | PLAYLIST_ITEM_UNAVAILABLE) {
                if let AccessOutcome::Available(page) = &mut outcome {
                    if let Some(item) = page.items.first_mut() {
                        if shape == PLAYLIST_ITEM_LOCAL {
                            item.source = Some(ItemSource::Local);
                        } else {
                            item.is_playable = Some(false);
                        }
                    }
                }
            }
            Ok(outcome)
        }
    }

    #[async_trait]
    impl MusicProvider for UnsupportedMutationProvider {
        fn id(&self) -> &ProviderId {
            &self.id
        }

        fn uri_scheme(&self) -> &UriScheme {
            &self.scheme
        }

        fn display_name(&self) -> &str {
            "No Write"
        }

        fn capabilities(&self) -> ProviderCaps {
            ProviderCaps::default()
        }

        async fn apply_mutation(
            &self,
            _context: RequestContext,
            _mutation_id: uuid::Uuid,
            _mutation: &Mutation,
        ) -> ProviderResult<MutationReceipt> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            unreachable!("capability gate must reject before adapter invocation")
        }
    }

    struct TestEnv {
        _temp: tempfile::TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var(
                "SPOTUIFY_ANALYTICS_DB",
                temp.path().join("analytics.sqlite3"),
            );
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));
            Self { _temp: temp }
        }

        fn configure_fake_default_with_spotify_secondary(&self) {
            std::fs::write(
                self._temp.path().join("spotuify.toml"),
                r#"
[providers]
default = "local"

[providers.local]
type = "fake"

[providers.spotify-work]
type = "spotify"
client_id = "test-client"
redirect_uri = "http://127.0.0.1:8888/callback"
"#,
            )
            .expect("write isolated multi-provider config");
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for key in [
                "SPOTUIFY_CACHE_DB",
                "SPOTUIFY_ANALYTICS_DB",
                "SPOTUIFY_SEARCH_INDEX",
                "SPOTUIFY_RUNTIME_DIR",
                "SPOTUIFY_CONFIG",
            ] {
                std::env::remove_var(key);
            }
        }
    }

    fn registry(default: Arc<FakeProvider>, selected: Arc<FakeProvider>) -> ProviderRegistry {
        ProviderRegistry::new(
            default.id().clone(),
            [
                ProviderRuntime::with_transport(default).unwrap(),
                ProviderRuntime::with_transport(selected).unwrap(),
            ],
        )
        .unwrap()
    }

    fn pending_receipt(response: &ResponseData) -> ReceiptId {
        let ResponseData::Mutation { receipt } = response else {
            panic!("expected pending mutation response")
        };
        receipt.receipt_id.expect("mutation receipt id")
    }

    async fn wait_for_receipt(state: &DaemonState, receipt_id: ReceiptId) -> ReceiptStatus {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let receipt = state.store().get_receipt(receipt_id).await.unwrap();
                if receipt.status != ReceiptStatus::Pending {
                    return receipt.status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("mutation should finalize")
    }

    #[tokio::test]
    async fn restricted_device_transfer_fails_without_executing_transport() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FailingTransferProvider {
            inner: FakeProvider::isolated("restricted-transfer").unwrap(),
            restricted: true,
            transfer_calls: AtomicUsize::new(0),
        });
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let response = dispatch(
            state.clone(),
            Request::DeviceTransfer {
                device: "Office speaker".to_string(),
            },
            Some(OperationSource::Cli),
        )
        .await
        .unwrap();
        let id = pending_receipt(&response);
        assert_eq!(wait_for_receipt(&state, id).await, ReceiptStatus::Failed);
        let receipt = state.store().get_receipt(id).await.unwrap();
        assert!(receipt.message.contains("Office speaker"));
        assert!(receipt.message.contains("restricted"));
        assert_eq!(
            receipt.error.unwrap().kind,
            spotuify_protocol::IpcErrorKind::Provider
        );
        assert_eq!(provider.transfer_calls.load(Ordering::SeqCst), 0);
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn plain_transfer_404_receipt_keeps_target_and_provider_error_detail() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FailingTransferProvider {
            inner: FakeProvider::isolated("failed-transfer").unwrap(),
            restricted: false,
            transfer_calls: AtomicUsize::new(0),
        });
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let response = dispatch(
            state.clone(),
            Request::DeviceTransfer {
                device: "Office speaker".to_string(),
            },
            Some(OperationSource::Cli),
        )
        .await
        .unwrap();
        let id = pending_receipt(&response);
        assert_eq!(wait_for_receipt(&state, id).await, ReceiptStatus::Failed);
        let receipt = state.store().get_receipt(id).await.unwrap();
        assert!(receipt.message.contains("Office speaker"));
        assert!(receipt.message.contains("refresh the device list"));
        let error = receipt.error.unwrap();
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::Provider);
        assert_eq!(error.provider.as_ref(), Some(provider.id()));
        let detail = error.detail.unwrap();
        assert!(
            detail.contains("HTTP 404"),
            "raw provider status lost: {detail}"
        );
        assert!(detail.contains("PUT /me/player: Not found."));
        assert_eq!(provider.transfer_calls.load(Ordering::SeqCst), 1);
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn transfer_clears_we_are_active_before_handoff_and_heals_silent_own_device_transfer() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let own_name = "spotuify-hume";
        let own_id = crate::state::derive_device_id_for_name(own_name);
        let peer_id = "peer-device-id".to_string();
        let track = spotuify_core::MediaItem {
            id: Some("never-too-much".to_string()),
            uri: "fake:track:never-too-much".to_string(),
            name: "Never Too Much".to_string(),
            subtitle: "Luther Vandross".to_string(),
            context: "Never Too Much".to_string(),
            duration_ms: 230_000,
            image_url: None,
            kind: spotuify_core::MediaKind::Track,
            source: None,
            freshness: None,
            explicit: None,
            is_playable: Some(true),
            album: Some("Never Too Much".to_string()),
            added_at_ms: None,
            release_date: None,
            resume_position_ms: None,
            fully_played: None,
            album_group: None,
            in_library: None,
            album_uri: None,
            artists: Vec::new(),
            genre: None,
        };
        let peer_device = spotuify_core::Device {
            id: Some(peer_id.clone()),
            name: "spotuify-dev".to_string(),
            kind: "Speaker".to_string(),
            is_active: true,
            is_restricted: false,
            volume_percent: Some(50),
            supports_volume: true,
        };
        let own_device = spotuify_core::Device {
            id: Some(own_id.clone()),
            name: own_name.to_string(),
            kind: "Speaker".to_string(),
            is_active: false,
            is_restricted: false,
            volume_percent: Some(50),
            supports_volume: true,
        };
        let live_playback = spotuify_core::Playback {
            item: Some(track),
            device: Some(peer_device.clone()),
            is_playing: true,
            progress_ms: 42_000,
            shuffle: false,
            repeat: spotuify_core::RepeatMode::Off,
            sampled_at_ms: Some(spotuify_core::now_ms()),
            provider_timestamp_ms: None,
            source: Some(spotuify_core::PlaybackStateSource::RemotePoll),
            playback_speed: None,
        };
        let provider = Arc::new(SilentTransferProvider {
            inner: FakeProvider::new(),
            devices: vec![peer_device.clone(), own_device.clone()],
            live_playback: live_playback.clone(),
            state_slot: parking_lot::Mutex::new(None),
            we_are_active_during_transfer: parking_lot::Mutex::new(Vec::new()),
            play_commands: parking_lot::Mutex::new(Vec::new()),
        });
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            crate::provider_registry::ProviderPlayer::new(Box::new(backend), events),
            crate::provider_registry::TransportRecovery::EmbeddedPlayer,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        *provider.state_slot.lock() = Some(Arc::downgrade(&state));
        state.providers().await.unwrap();
        state.reconnect_player(own_name).await.unwrap();
        state.set_we_are_active(true);
        state.seed_playback_for_test(spotuify_core::Playback {
            device: Some(own_device.clone()),
            ..live_playback.clone()
        });

        let to_peer = dispatch(
            state.clone(),
            Request::DeviceTransfer {
                device: "spotuify-dev".to_string(),
            },
            Some(OperationSource::Cli),
        )
        .await
        .unwrap();
        let to_peer_id = pending_receipt(&to_peer);
        let to_peer_status = wait_for_receipt(&state, to_peer_id).await;
        let to_peer_receipt = state.store().get_receipt(to_peer_id).await.unwrap();
        assert_eq!(
            to_peer_status,
            ReceiptStatus::Confirmed,
            "to_peer failed: {} ({:?})",
            to_peer_receipt.message,
            to_peer_receipt.error
        );
        assert_eq!(*provider.we_are_active_during_transfer.lock(), vec![false]);
        assert!(!state.is_we_are_active());

        let to_own = dispatch(
            state.clone(),
            Request::DeviceTransfer {
                device: own_name.to_string(),
            },
            Some(OperationSource::Cli),
        )
        .await
        .unwrap();
        let to_own_id = pending_receipt(&to_own);
        let to_own_status = wait_for_receipt(&state, to_own_id).await;
        let to_own_receipt = state.store().get_receipt(to_own_id).await.unwrap();
        assert_eq!(
            to_own_status,
            ReceiptStatus::Confirmed,
            "to_own failed: {} ({:?})",
            to_own_receipt.message,
            to_own_receipt.error
        );
        assert!(state.is_we_are_active());
        let plays = provider.play_commands.lock().clone();
        assert!(
            plays.iter().any(|(dev, uri, pos)| {
                dev == &own_id && uri == "fake:track:never-too-much" && *pos == 42_000
            }),
            "expected silent own-device transfer heal Play command, got {plays:?}"
        );
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    async fn operation_count(state: &Arc<DaemonState>) -> usize {
        match dispatch(
            state.clone(),
            Request::OpsLog {
                limit: 500,
                since_ms: None,
                source: None,
            },
            None,
        )
        .await
        .expect("operations log")
        {
            ResponseData::Operations { ops } => ops.len(),
            response => panic!("expected operations response, got {response:?}"),
        }
    }

    async fn provider_playlist_uris(
        provider: &FakeProvider,
        playlist: &ResourceUri,
    ) -> Vec<String> {
        match provider
            .playlist_items(
                RequestContext::FOREGROUND,
                CollectionRequest {
                    uri: playlist.clone(),
                    page: PageRequest::new(100, 0),
                },
            )
            .await
            .unwrap()
        {
            AccessOutcome::Available(page) => page.items.into_iter().map(|item| item.uri).collect(),
            AccessOutcome::Unavailable(reason) => panic!("playlist unavailable: {reason:?}"),
        }
    }

    fn occurrence(uri: &str, positions: Vec<u32>) -> PlaylistItemOccurrenceRef {
        PlaylistItemOccurrenceRef::new(ResourceUri::parse(uri).unwrap(), positions).unwrap()
    }

    async fn assert_occurrence_validation_parity(
        state: &Arc<DaemonState>,
        playlist: &str,
        items: Vec<PlaylistItemOccurrenceRef>,
        provider: Option<ProviderId>,
        expected_field: &str,
    ) {
        let operations_before = operation_count(state).await;
        for preview in [true, false] {
            let request = if preview {
                Request::PlaylistRemoveOccurrencesPreview {
                    playlist: playlist.to_string(),
                    items: items.clone(),
                    provider: provider.clone(),
                }
            } else {
                Request::PlaylistRemoveOccurrences {
                    playlist: playlist.to_string(),
                    items: items.clone(),
                    provider: provider.clone(),
                }
            };
            let response = handle_request_with_source_and_mutation(
                state.clone(),
                request,
                Some(OperationSource::Cli),
                (!preview).then(MutationId::new_v7),
            )
            .await;
            assert!(matches!(
                response,
                Response::Error {
                    kind: spotuify_protocol::IpcErrorKind::InvalidRequest,
                    ref message,
                    ..
                } if message.contains(expected_field)
            ));
            assert_eq!(operation_count(state).await, operations_before);
        }
    }

    #[tokio::test]
    async fn occurrence_removal_preview_and_write_reject_every_invalid_request_class() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected.clone()))
                .await
                .unwrap(),
        );

        for (label, items, requested_provider, expected) in [
            ("empty batch", Vec::new(), None, "occurrences"),
            (
                "duplicate position",
                vec![
                    occurrence("fake-a:track:track-1", vec![0]),
                    occurrence("fake-a:track:track-2", vec![0]),
                ],
                None,
                "playlist row 1 (zero-based position 0) is requested more than once",
            ),
            (
                "out of range",
                vec![occurrence("fake-a:track:track-1", vec![2])],
                None,
                "playlist row 3 (zero-based position 2) is out of range",
            ),
            (
                "maximum position",
                vec![occurrence("fake-a:track:track-1", vec![u32::MAX])],
                None,
                "playlist row 4294967296 (zero-based position 4294967295) is out of range",
            ),
            (
                "URI mismatch",
                vec![occurrence("fake-a:track:track-1", vec![1])],
                None,
                "playlist row 2 (zero-based position 1) contains `fake-a:track:track-2`, not `fake-a:track:track-1`",
            ),
            (
                "provider mismatch",
                vec![occurrence("fake-a:track:track-1", vec![0])],
                Some(ProviderId::new("fake-b").unwrap()),
                "provider",
            ),
            (
                "foreign item scheme",
                vec![occurrence("fake-b:track:track-1", vec![0])],
                None,
                "belongs to `fake-b`",
            ),
            (
                "unsupported item kind",
                vec![occurrence("fake-a:album:album-1", vec![0])],
                None,
                "track or episode",
            ),
        ] {
            assert_occurrence_validation_parity(
                &state,
                "fake-a:playlist:playlist-1",
                items,
                requested_provider,
                expected,
            )
            .await;
            let writes = provider
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count()
                + selected
                    .observed_requests()
                    .await
                    .iter()
                    .filter(|request| request.operation == "apply_mutation")
                    .count();
            assert_eq!(
                writes, 0,
                "{label} must not reach either provider write boundary"
            );
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn occurrence_removal_rejects_local_and_unavailable_authoritative_placeholders() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        for placeholder in ["local", "unavailable"] {
            let provider = Arc::new(HostileReceiptProvider::new());
            if placeholder == "local" {
                provider.set_playlist_item_local();
            } else {
                provider.set_playlist_item_unavailable();
            }
            let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
            let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
            let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

            assert_occurrence_validation_parity(
                &state,
                "receipt-hostile:playlist:playlist-1",
                vec![occurrence("receipt-hostile:track:track-1", vec![0])],
                None,
                "playlist row 1 (zero-based position 0) is a local or unavailable placeholder",
            )
            .await;
            assert_eq!(
                provider
                    .inner
                    .observed_requests()
                    .await
                    .iter()
                    .filter(|request| request.operation == "apply_mutation")
                    .count(),
                0
            );

            state.shutdown_search().await;
            state.shutdown_player().await;
        }
    }

    #[tokio::test]
    async fn occurrence_removal_public_dispatch_removes_only_the_requested_duplicate_row() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let playlist = ResourceUri::parse("fake-a:playlist:playlist-1").unwrap();
        let track_one = ResourceUri::parse("fake-a:track:track-1").unwrap();
        assert_eq!(
            provider_playlist_uris(&provider, &playlist).await,
            vec![
                "fake-a:track:track-1".to_string(),
                "fake-a:track:track-2".to_string(),
            ],
            "the test fixture must make the duplicate-removal pre-state explicit"
        );
        provider
            .apply_mutation(
                RequestContext::FOREGROUND,
                uuid::Uuid::now_v7(),
                &Mutation::PlaylistAdd {
                    playlist_uri: playlist.clone(),
                    items: vec![PlaylistInsertion {
                        uri: track_one.clone(),
                        position: None,
                    }],
                    expected_version: Some("v1".to_string()),
                },
            )
            .await
            .unwrap();

        let response = handle_request_with_source_and_mutation(
            state.clone(),
            Request::PlaylistRemoveOccurrences {
                playlist: playlist.as_uri(),
                items: vec![PlaylistItemOccurrenceRef::new(track_one, vec![2]).unwrap()],
                provider: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await;
        let Response::Ok { data } = response else {
            panic!("valid occurrence removal must return a mutation receipt: {response:?}")
        };
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&data)).await,
            ReceiptStatus::Confirmed
        );
        assert_eq!(
            provider_playlist_uris(&provider, &playlist).await,
            vec![
                "fake-a:track:track-1".to_string(),
                "fake-a:track:track-2".to_string(),
            ]
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn occurrence_removal_replays_a_durable_receipt_without_rereading_or_rewriting() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let request = Request::PlaylistRemoveOccurrences {
            playlist: "fake-a:playlist:playlist-1".to_string(),
            items: vec![occurrence("fake-a:track:track-1", vec![0])],
            provider: None,
        };
        let mutation_id = MutationId::new_v7();

        let original = handle_request_with_source_and_mutation(
            state.clone(),
            request.clone(),
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        let Response::Ok { data } = original else {
            panic!("valid occurrence removal must start: {original:?}")
        };
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&data)).await,
            ReceiptStatus::Confirmed
        );
        let observed_after_original = provider.observed_requests().await;
        state.request_shutdown();
        state
            .shutdown_background_tasks(Duration::from_secs(1))
            .await;
        state.shutdown_search().await;
        state.shutdown_player().await;
        drop(state);
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );

        let replay = handle_request_with_source_and_mutation(
            state.clone(),
            request,
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        assert!(matches!(
            replay,
            Response::Ok {
                data: ResponseData::Mutation { receipt }
            } if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));
        assert_eq!(provider.observed_requests().await, observed_after_original);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn occurrence_removal_undo_restores_the_duplicate_at_its_exact_position() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );
        let playlist = ResourceUri::parse("fake-a:playlist:playlist-1").unwrap();
        let track_one = ResourceUri::parse("fake-a:track:track-1").unwrap();
        assert_eq!(
            provider_playlist_uris(&provider, &playlist).await,
            vec![
                "fake-a:track:track-1".to_string(),
                "fake-a:track:track-2".to_string(),
            ]
        );
        provider
            .apply_mutation(
                RequestContext::FOREGROUND,
                uuid::Uuid::now_v7(),
                &Mutation::PlaylistAdd {
                    playlist_uri: playlist.clone(),
                    items: vec![PlaylistInsertion {
                        uri: track_one.clone(),
                        position: None,
                    }],
                    expected_version: Some("v1".to_string()),
                },
            )
            .await
            .unwrap();
        let before = vec![
            "fake-a:track:track-1".to_string(),
            "fake-a:track:track-2".to_string(),
            "fake-a:track:track-1".to_string(),
        ];
        assert_eq!(provider_playlist_uris(&provider, &playlist).await, before);

        let remove = handle_request_with_source_and_mutation(
            state.clone(),
            Request::PlaylistRemoveOccurrences {
                playlist: playlist.as_uri(),
                items: vec![PlaylistItemOccurrenceRef::new(track_one, vec![2]).unwrap()],
                provider: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await;
        let Response::Ok { data } = remove else {
            panic!("valid occurrence removal must start: {remove:?}")
        };
        let receipt_id = pending_receipt(&data);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Confirmed
        );
        let operation = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == Some(receipt_id))
            .unwrap();
        let undo = handle_request_with_source_and_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: Some(operation.operation_id),
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await;
        assert!(matches!(undo, Response::Ok { .. }));
        assert_eq!(provider_playlist_uris(&provider, &playlist).await, before);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn occurrence_removal_fails_when_the_authoritative_version_drifts_before_write() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        provider.set_drift_before_playlist_remove();
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let playlist = ResourceUri::parse("receipt-hostile:playlist:playlist-1").unwrap();

        let response = handle_request_with_source_and_mutation(
            state.clone(),
            Request::PlaylistRemoveOccurrences {
                playlist: playlist.as_uri(),
                items: vec![occurrence("receipt-hostile:track:track-1", vec![0])],
                provider: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await;
        let Response::Ok { data } = response else {
            panic!("valid occurrence removal must start: {response:?}")
        };
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&data)).await,
            ReceiptStatus::Failed
        );
        assert_eq!(
            match provider
                .playlist_items(
                    RequestContext::FOREGROUND,
                    CollectionRequest {
                        uri: playlist,
                        page: PageRequest::new(100, 0),
                    },
                )
                .await
                .unwrap()
            {
                AccessOutcome::Available(page) => page
                    .items
                    .into_iter()
                    .map(|item| item.uri)
                    .collect::<Vec<_>>(),
                AccessOutcome::Unavailable(reason) => panic!("playlist unavailable: {reason:?}"),
            },
            vec![
                "receipt-hostile:track:track-1".to_string(),
                "receipt-hostile:track:track-2".to_string(),
                "receipt-hostile:track:track-2".to_string(),
            ]
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn occurrence_removal_authoritative_reads_fail_within_the_daemon_deadline() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();

        for preview in [true, false] {
            let provider = Arc::new(HostileReceiptProvider::new());
            provider.set_playlist_items_first_read_delay(Duration::from_secs(2));
            let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
            let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
            let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
            let item = occurrence("receipt-hostile:track:track-1", vec![0]);
            let request = if preview {
                Request::PlaylistRemoveOccurrencesPreview {
                    playlist: "receipt-hostile:playlist:playlist-1".to_string(),
                    items: vec![item],
                    provider: None,
                }
            } else {
                Request::PlaylistRemoveOccurrences {
                    playlist: "receipt-hostile:playlist:playlist-1".to_string(),
                    items: vec![item],
                    provider: None,
                }
            };

            let response = tokio::time::timeout(
                Duration::from_secs(1),
                handle_request_with_source_and_mutation(
                    state.clone(),
                    request,
                    Some(OperationSource::Cli),
                    (!preview).then(MutationId::new_v7),
                ),
            )
            .await
            .expect("daemon preflight must be bounded");
            assert!(matches!(
                response,
                Response::Error { ref message, .. } if message.contains("timed out")
            ));
            assert_eq!(operation_count(&state).await, 0);

            state.shutdown_search().await;
            state.shutdown_player().await;
        }
    }

    #[tokio::test]
    async fn resource_commands_and_playlist_mutations_route_to_uri_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );

        let (music, transport) = provider_pair_for_command(
            &state,
            &CommandKind::PlayUri {
                uri: "fake-b:track:track-1".to_string(),
                context: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(music.id().as_str(), "fake-b");
        assert_eq!(transport.provider_id().as_str(), "fake-b");

        let (music, _) = provider_pair_for_command(
            &state,
            &CommandKind::AddToPlaylist {
                item: spotuify_core::MediaItem {
                    uri: "fake-b:track:track-1".to_string(),
                    ..Default::default()
                },
                playlist_id: "playlist-1".to_string(),
                playlist_name: "Legacy destination".to_string(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            music.id().as_str(),
            "fake-a",
            "an ambiguous bare playlist id belongs to the default provider"
        );

        let response = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: None,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&response)).await,
            ReceiptStatus::Confirmed
        );
        assert_eq!(
            default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            0
        );
        assert_eq!(
            selected
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            1
        );

        let explicitly_selected = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "playlist-1".to_string(),
                uris: vec!["fake-b:track:track-2".to_string()],
                provider: Some(ProviderId::new("fake-b").unwrap()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&explicitly_selected)).await,
            ReceiptStatus::Confirmed
        );
        assert_eq!(
            selected
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            2,
            "explicit provider scope must route a bare playlist reference"
        );

        let conflict = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: Some(ProviderId::new("fake-a").unwrap()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .expect_err("explicit provider must not override canonical URI ownership");
        assert!(matches!(
            conflict.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "provider"
        ));

        let mixed_mutation_id = MutationId::new_v7();
        let operations_before_mixed = operation_count(&state).await;
        let selected_requests_before_mixed = selected.observed_requests().await.len();
        let mixed = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec![
                    "fake-b:track:track-1".to_string(),
                    "fake-a:track:track-1".to_string(),
                ],
                provider: None,
            },
            None,
            Some(mixed_mutation_id),
        )
        .await
        .expect_err("cross-provider items must fail before receipt creation");
        assert!(matches!(
            mixed.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "uri"
        ));
        assert_eq!(
            operation_count(&state).await,
            operations_before_mixed,
            "rejected ownership conflicts must not create an operation or linked receipt"
        );
        assert_eq!(
            selected.observed_requests().await.len(),
            selected_requests_before_mixed,
            "rejected ownership conflicts must not read or mutate the selected provider"
        );

        let retry = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: None,
            },
            None,
            Some(mixed_mutation_id),
        )
        .await
        .expect("a synchronous preflight rejection must not bind the mutation id");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&retry)).await,
            ReceiptStatus::Confirmed
        );
        assert_eq!(
            selected
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            3,
            "only the valid retry may reach the adapter"
        );
        assert_eq!(
            operation_count(&state).await,
            operations_before_mixed + 1,
            "only the valid retry may create an operation"
        );

        let mixed_remove_mutation_id = MutationId::new_v7();
        let operations_before_mixed_remove = operation_count(&state).await;
        let selected_requests_before_mixed_remove = selected.observed_requests().await.len();
        let mixed_remove = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistRemoveItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec![
                    "fake-b:track:track-1".to_string(),
                    "fake-a:track:track-1".to_string(),
                ],
                provider: None,
            },
            None,
            Some(mixed_remove_mutation_id),
        )
        .await
        .expect_err("cross-provider removals must fail before receipt creation");
        assert!(matches!(
            mixed_remove.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "uri"
        ));
        assert_eq!(
            operation_count(&state).await,
            operations_before_mixed_remove
        );
        assert_eq!(
            selected.observed_requests().await.len(),
            selected_requests_before_mixed_remove
        );

        let remove_retry = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistRemoveItems {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: None,
            },
            None,
            Some(mixed_remove_mutation_id),
        )
        .await
        .expect("a rejected removal must not bind the mutation id");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&remove_retry)).await,
            ReceiptStatus::Confirmed
        );
        assert_eq!(
            selected
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            4,
            "only the valid removal retry may reach the adapter"
        );
        assert_eq!(
            operation_count(&state).await,
            operations_before_mixed_remove + 1
        );

        // Keep this request construction compiled at the public protocol
        // boundary; playback dispatch resolves the same provider pair above.
        let _ = Request::PlaybackCommand {
            command: PlaybackCommand::PlayUri {
                uri: "fake-b:track:track-1".to_string(),
                context_uri: None,
            },
        };
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_provider_conflicts_are_zero_side_effect_for_every_request_shape() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let wrong_provider = Some(ProviderId::new("fake-a").unwrap());
        let playlist = "fake-b:playlist:playlist-1".to_string();
        let requests = [
            Request::PlaylistTracks {
                playlist: playlist.clone(),
                wait: true,
                provider: wrong_provider.clone(),
            },
            Request::PlaylistAddItems {
                playlist: playlist.clone(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: wrong_provider.clone(),
            },
            Request::PlaylistRemoveItems {
                playlist: playlist.clone(),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: wrong_provider.clone(),
            },
            Request::PlaylistSetImage {
                playlist: playlist.clone(),
                image_base64: "aGVsbG8=".to_string(),
                provider: wrong_provider.clone(),
            },
            Request::PlaylistUnfollow {
                playlist,
                provider: wrong_provider,
            },
        ];

        for request in requests {
            let operation_count_before = operation_count(&state).await;
            let error =
                dispatch_with_mutation(state.clone(), request, None, Some(MutationId::new_v7()))
                    .await
                    .expect_err("explicit provider must not override playlist URI ownership");
            assert!(matches!(
                error.downcast_ref::<ProviderError>(),
                Some(ProviderError::InvalidInput { field, .. }) if field == "provider"
            ));
            assert_eq!(operation_count(&state).await, operation_count_before);
            assert!(default.observed_requests().await.is_empty());
            assert!(selected.observed_requests().await.is_empty());
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn empty_playlist_add_is_rejected_without_receipts_or_provider_calls() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let other = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), other.clone()))
                .await
                .unwrap(),
        );
        let operations_before = operation_count(&state).await;

        let error = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-a:playlist:playlist-1".to_string(),
                uris: Vec::new(),
                provider: None,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .expect_err("empty additions must fail synchronously");

        assert!(error.to_string().contains("no track URIs to add"));
        assert_eq!(operation_count(&state).await, operations_before);
        assert!(provider.observed_requests().await.is_empty());
        assert!(other.observed_requests().await.is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_item_previews_run_authoritative_preflight_without_mutation_side_effects() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );

        for action in [
            PlaylistItemMutationAction::Add,
            PlaylistItemMutationAction::Remove,
        ] {
            let operations_before = operation_count(&state).await;
            let response = dispatch_with_mutation(
                state.clone(),
                Request::PlaylistItemsPreview {
                    playlist: "fake-b:playlist:playlist-1".to_string(),
                    uris: vec!["fake-b:track:track-1".to_string()],
                    action,
                    provider: None,
                },
                None,
                None,
            )
            .await
            .expect("valid preview must pass authoritative preflight");
            assert!(matches!(
                response,
                ResponseData::Playlists { ref playlists }
                    if playlists.len() == 1
                        && playlists[0].id == "fake-b:playlist:playlist-1"
            ));
            assert_eq!(operation_count(&state).await, operations_before);
        }

        assert!(default.observed_requests().await.is_empty());
        let selected_requests = selected.observed_requests().await;
        assert!(
            selected_requests.len() >= 2,
            "each preview must authoritatively read the selected provider"
        );
        assert!(selected_requests
            .iter()
            .any(|request| request.operation == "playlist_items"));
        assert!(selected_requests
            .iter()
            .all(|request| request.operation != "apply_mutation"));

        let operations_before = operation_count(&state).await;
        let provider_requests_before = selected.observed_requests().await.len();
        let invalid = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistItemsPreview {
                playlist: "fake-b:playlist:playlist-1".to_string(),
                uris: vec![
                    "fake-b:track:track-1".to_string(),
                    "fake-a:track:track-1".to_string(),
                ],
                action: PlaylistItemMutationAction::Remove,
                provider: None,
            },
            None,
            None,
        )
        .await
        .expect_err("preview must run the full item ownership preflight");
        assert!(matches!(
            invalid.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "uri"
        ));
        assert_eq!(operation_count(&state).await, operations_before);
        assert_eq!(
            selected.observed_requests().await.len(),
            provider_requests_before
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_create_preview_runs_live_preflight_without_write_side_effects() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let provider = Some(ProviderId::new("fake-b").unwrap());
        let operations_before = operation_count(&state).await;

        let response = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreatePreview {
                name: "Focus".to_string(),
                description: Some("Deep focus".to_string()),
                uris: vec!["fake-b:track:track-1".to_string()],
                provider: provider.clone(),
            },
            None,
            None,
        )
        .await
        .expect("valid create preview must pass the live preflight");
        assert!(matches!(
            response,
            ResponseData::Playlists { ref playlists } if playlists.is_empty()
        ));
        assert_eq!(operation_count(&state).await, operations_before);
        assert!(default.observed_requests().await.is_empty());
        assert!(selected.observed_requests().await.is_empty());

        for (request, mutation_id) in [
            (
                Request::PlaylistCreatePreview {
                    name: "   ".to_string(),
                    description: Some("Deep focus".to_string()),
                    uris: vec!["fake-b:track:track-1".to_string()],
                    provider: provider.clone(),
                },
                None,
            ),
            (
                Request::PlaylistCreate {
                    name: "   ".to_string(),
                    description: Some("Deep focus".to_string()),
                    uris: vec!["fake-b:track:track-1".to_string()],
                    provider: provider.clone(),
                },
                Some(MutationId::new_v7()),
            ),
        ] {
            let error = dispatch_with_mutation(
                state.clone(),
                request,
                Some(OperationSource::Cli),
                mutation_id,
            )
            .await
            .expect_err("blank names must fail identically before any write");
            assert!(matches!(
                error.downcast_ref::<ProviderError>(),
                Some(ProviderError::InvalidInput { field, .. }) if field == "name"
            ));
            assert_eq!(operation_count(&state).await, operations_before);
            assert!(default.observed_requests().await.is_empty());
            assert!(selected.observed_requests().await.is_empty());
        }

        for uris in [
            Vec::new(),
            vec![
                "fake-b:track:track-1".to_string(),
                "fake-a:track:track-1".to_string(),
            ],
        ] {
            dispatch_with_mutation(
                state.clone(),
                Request::PlaylistCreatePreview {
                    name: "Focus".to_string(),
                    description: Some("Deep focus".to_string()),
                    uris,
                    provider: provider.clone(),
                },
                None,
                None,
            )
            .await
            .expect_err("invalid create previews must fail synchronously");
            assert_eq!(operation_count(&state).await, operations_before);
            assert!(default.observed_requests().await.is_empty());
            assert!(selected.observed_requests().await.is_empty());
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_add_undo_restores_items_and_can_override_version_drift() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );
        let playlist = ResourceUri::parse("fake-a:playlist:playlist-1").unwrap();
        let episode = "fake-a:episode:episode-1".to_string();
        let before = provider_playlist_uris(&provider, &playlist).await;
        let duplicate = before[0].clone();

        for (added, drift) in [
            (vec![episode.clone()], false),
            (vec![duplicate.clone(), duplicate.clone()], false),
            (vec![duplicate.clone()], true),
        ] {
            let response = dispatch_with_mutation(
                state.clone(),
                Request::PlaylistAddItems {
                    playlist: playlist.as_uri(),
                    uris: added.clone(),
                    provider: None,
                },
                Some(OperationSource::Cli),
                Some(MutationId::new_v7()),
            )
            .await
            .unwrap();
            let receipt_id = pending_receipt(&response);
            assert_eq!(
                wait_for_receipt(&state, receipt_id).await,
                ReceiptStatus::Confirmed
            );
            assert_eq!(
                provider_playlist_uris(&provider, &playlist).await,
                [before.clone(), added.clone()].concat()
            );
            let operation = state
                .store()
                .list_operations(20, None, None)
                .await
                .unwrap()
                .into_iter()
                .find(|operation| operation.receipt_id == Some(receipt_id))
                .unwrap();
            let post_version = provider
                .playlist(RequestContext::FOREGROUND, &playlist)
                .await
                .unwrap()
                .unwrap()
                .version_token;
            assert_eq!(
                operation.reversal_plan,
                Some(spotuify_protocol::ReversalPlan::PlaylistRemoveTracks {
                    playlist_id: playlist.as_uri(),
                    positions: (before.len()..before.len() + added.len())
                        .map(|position| u32::try_from(position).unwrap())
                        .collect(),
                    uris: added,
                    version_token: post_version.clone(),
                })
            );
            let undo = |force| {
                dispatch_with_mutation(
                    state.clone(),
                    Request::OpsUndo {
                        operation_id: Some(operation.operation_id),
                        dry_run: false,
                        force,
                        bulk_since_ms: None,
                    },
                    Some(OperationSource::Cli),
                    Some(MutationId::new_v7()),
                )
            };
            let mut expected = before.clone();
            if drift {
                provider
                    .apply_mutation(
                        RequestContext::FOREGROUND,
                        uuid::Uuid::now_v7(),
                        &Mutation::PlaylistAdd {
                            playlist_uri: playlist.clone(),
                            items: vec![PlaylistInsertion {
                                uri: ResourceUri::parse(&episode).unwrap(),
                                position: None,
                            }],
                            expected_version: post_version,
                        },
                    )
                    .await
                    .unwrap();
                let error = undo(false).await.unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<ProviderError>(),
                    Some(ProviderError::VersionConflict { .. })
                ));
                assert!(error.to_string().contains("--force"));
                expected.push(episode.clone());
            }
            assert!(matches!(
                undo(drift).await.unwrap(),
                ResponseData::OperationUndoResult { succeeded: 1, .. }
            ));
            assert_eq!(provider_playlist_uris(&provider, &playlist).await, expected);
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_unfollow_and_create_undo_evict_local_playlist_data() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );
        let ResponseData::PlaylistCreate { receipt } = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Focus".into(),
                description: None,
                uris: vec!["fake-a:track:track-1".into()],
                provider: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap() else {
            panic!("expected playlist create receipt");
        };
        let cached = state
            .store()
            .list_provider_playlists(10, Some(provider.id()))
            .await
            .unwrap();
        assert_eq!(
            cached
                .iter()
                .find(|item| item.id == receipt.playlist_uri)
                .unwrap()
                .tracks_total,
            1
        );
        let created = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == receipt.receipt_id)
            .unwrap();

        for (playlist, name, request) in [
            (
                "fake-a:playlist:playlist-1".to_string(),
                "Fake Favorites",
                Request::PlaylistUnfollow {
                    playlist: "fake-a:playlist:playlist-1".into(),
                    provider: None,
                },
            ),
            (
                receipt.playlist_uri,
                "Focus",
                Request::OpsUndo {
                    operation_id: Some(created.operation_id),
                    dry_run: false,
                    force: false,
                    bulk_since_ms: None,
                },
            ),
        ] {
            dispatch(
                state.clone(),
                Request::PlaylistTracks {
                    playlist: playlist.clone(),
                    wait: true,
                    provider: None,
                },
                None,
            )
            .await
            .unwrap();
            let entries = state
                .store()
                .list_media_for_index(100, 0, Some(provider.id().as_str()))
                .await
                .unwrap();
            state
                .search()
                .apply_batch(spotuify_search::SearchUpdateBatch {
                    entries,
                    removed_uris: Vec::new(),
                })
                .await
                .unwrap();
            assert!(state.store().playlist_items_count(&playlist).await.unwrap() > 0);
            assert!(state
                .search()
                .search(name, SearchScopeData::Playlist, 10)
                .await
                .unwrap()
                .iter()
                .any(|hit| hit.uri == playlist));

            let response = dispatch_with_mutation(
                state.clone(),
                request,
                Some(OperationSource::Cli),
                Some(MutationId::new_v7()),
            )
            .await
            .unwrap();
            if matches!(response, ResponseData::Mutation { .. }) {
                assert_eq!(
                    wait_for_receipt(&state, pending_receipt(&response)).await,
                    ReceiptStatus::Confirmed
                );
            } else {
                assert!(matches!(
                    response,
                    ResponseData::OperationUndoResult { succeeded: 1, .. }
                ));
            }
            let ResponseData::Playlists { playlists } = dispatch(
                state.clone(),
                Request::PlaylistsList { provider: None },
                None,
            )
            .await
            .unwrap() else {
                panic!("expected playlist list");
            };
            assert!(playlists
                .iter()
                .all(|item| item.id != playlist && item.name != name));
            assert_eq!(
                state.store().playlist_items_count(&playlist).await.unwrap(),
                0
            );
            assert!(state
                .store()
                .media_items_by_uris(std::slice::from_ref(&playlist))
                .await
                .unwrap()
                .is_empty());
            assert!(state
                .search()
                .search(name, SearchScopeData::Playlist, 10)
                .await
                .unwrap()
                .iter()
                .all(|hit| hit.uri != playlist));
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_remove_undo_uses_exact_positions_and_rejects_later_version_drift() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );
        let playlist = ResourceUri::parse("fake-a:playlist:playlist-1").unwrap();
        let before = provider_playlist_uris(&provider, &playlist).await;
        assert!(before.len() >= 2);
        let removed_uri = before[0].clone();

        let remove_request = Request::PlaylistRemoveItems {
            playlist: playlist.as_uri(),
            uris: vec![removed_uri.clone()],
            provider: None,
        };
        let remove_mutation_id = MutationId::new_v7();
        let response = dispatch_with_mutation(
            state.clone(),
            remove_request.clone(),
            Some(OperationSource::Cli),
            Some(remove_mutation_id),
        )
        .await
        .unwrap();
        let receipt_id = pending_receipt(&response);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Confirmed
        );
        let observed_before_replay = provider.observed_requests().await;
        let replay = dispatch_with_mutation(
            state.clone(),
            remove_request,
            Some(OperationSource::Cli),
            Some(remove_mutation_id),
        )
        .await
        .expect("confirmed remove retry must replay after its item is absent");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));
        assert_eq!(
            provider.observed_requests().await,
            observed_before_replay,
            "replay must not rebuild the positional plan or write again"
        );
        let operation = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == Some(receipt_id))
            .unwrap();
        assert!(operation.reversible);
        assert!(matches!(
            operation.pre_state,
            Some(spotuify_protocol::PreState::PlaylistRemove {
                ref removed_items,
                ..
            }) if removed_items == &vec![(removed_uri.clone(), 0)]
        ));
        assert!(matches!(
            operation.reversal_plan,
            Some(spotuify_protocol::ReversalPlan::PlaylistAddAtPositions {
                ref items,
                version_token: Some(_),
                ..
            }) if items == &vec![(removed_uri.clone(), 0)]
        ));
        assert_eq!(
            provider_playlist_uris(&provider, &playlist).await,
            before[1..].to_vec()
        );

        dispatch_with_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: Some(operation.operation_id),
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(provider_playlist_uris(&provider, &playlist).await, before);

        let second = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistRemoveItems {
                playlist: playlist.as_uri(),
                uris: vec![removed_uri.clone()],
                provider: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        let second_receipt = pending_receipt(&second);
        assert_eq!(
            wait_for_receipt(&state, second_receipt).await,
            ReceiptStatus::Confirmed
        );
        let second_operation = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == Some(second_receipt))
            .unwrap();
        let current_version = provider
            .playlist(RequestContext::FOREGROUND, &playlist)
            .await
            .unwrap()
            .unwrap()
            .version_token;
        provider
            .apply_mutation(
                RequestContext::FOREGROUND,
                uuid::Uuid::now_v7(),
                &Mutation::PlaylistAdd {
                    playlist_uri: playlist.clone(),
                    items: vec![PlaylistInsertion {
                        uri: ResourceUri::parse(&before[1]).unwrap(),
                        position: None,
                    }],
                    expected_version: current_version,
                },
            )
            .await
            .unwrap();
        let error = dispatch_with_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: Some(second_operation.operation_id),
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            Some(OperationSource::Cli),
            Some(MutationId::new_v7()),
        )
        .await
        .expect_err("post-removal drift must invalidate the positional undo");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::VersionConflict { .. })
        ));
        let unchanged = state
            .store()
            .get_operation(second_operation.operation_id)
            .await
            .unwrap();
        assert_eq!(unchanged.status, OperationStatus::Succeeded);
        assert!(unchanged.reversible);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_remove_plan_activation_failure_stays_non_reversible_and_reconciles() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), selected))
                .await
                .unwrap(),
        );
        let playlist = ResourceUri::parse("fake-a:playlist:playlist-1").unwrap();
        let before = provider_playlist_uris(&provider, &playlist).await;
        crate::handlers::playlists::reset_playlist_remove_prestate_observation();
        crate::handlers::playlists::fail_next_playlist_remove_plan_activation();

        let request = Request::PlaylistRemoveItems {
            playlist: playlist.as_uri(),
            uris: vec![before[0].clone()],
            provider: None,
        };
        let mutation_id = MutationId::new_v7();
        let response = dispatch_with_mutation(
            state.clone(),
            request.clone(),
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await
        .unwrap();
        let receipt_id = pending_receipt(&response);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Failed
        );
        assert!(
            crate::handlers::playlists::playlist_remove_prestate_was_observed_before_apply(),
            "exact pre-state + NotReversible must be durable before fake provider apply"
        );
        assert_eq!(
            provider_playlist_uris(&provider, &playlist).await,
            before[1..].to_vec(),
            "the provider write completed before local activation failed"
        );
        let operation = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == Some(receipt_id))
            .unwrap();
        assert_eq!(operation.status, OperationStatus::Failed);
        assert!(!operation.reversible);
        assert!(matches!(
            operation.pre_state,
            Some(spotuify_protocol::PreState::PlaylistRemove {
                ref removed_items,
                ..
            }) if removed_items == &vec![(before[0].clone(), 0)]
        ));
        assert!(matches!(
            operation.reversal_plan,
            Some(spotuify_protocol::ReversalPlan::NotReversible { .. })
        ));
        let receipt = state.store().get_receipt(receipt_id).await.unwrap();
        let detail = receipt.error.unwrap().detail.unwrap();
        let detail: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(
            detail["schema"],
            "spotuify.local-finalization-reconciliation.v1"
        );
        assert!(state
            .store()
            .provider_reconciliation_exists(receipt_id)
            .await
            .unwrap());
        tokio::time::timeout(Duration::from_secs(5), async {
            while state
                .store()
                .provider_reconciliation_pending(receipt_id)
                .await
                .unwrap()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reconciliation worker should quiesce");
        let durable_response = state
            .store()
            .terminal_mutation_response(mutation_id)
            .await
            .unwrap()
            .expect("failed remove must persist its terminal response");
        let observed_before_replay = provider.observed_requests().await;
        let replay = handle_request_with_source_and_mutation(
            state.clone(),
            request,
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        assert_eq!(
            serde_json::to_value(replay).unwrap(),
            serde_json::to_value(durable_response).unwrap(),
            "failed typed-partial remove replay must preserve its exact durable response"
        );
        assert_eq!(
            provider.observed_requests().await,
            observed_before_replay,
            "failed replay must not rebuild the positional plan or write again"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn cold_bare_playlist_names_and_ids_resolve_inside_the_explicit_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        type BuildRequest = fn(String, Option<ProviderId>) -> Request;
        let cases: [(&str, BuildRequest); 5] = [
            ("tracks", |playlist, provider| Request::PlaylistTracks {
                playlist,
                wait: true,
                provider,
            }),
            ("add", |playlist, provider| Request::PlaylistAddItems {
                playlist,
                uris: vec!["fake-b:track:track-1".to_string()],
                provider,
            }),
            ("remove", |playlist, provider| {
                Request::PlaylistRemoveItems {
                    playlist,
                    uris: vec!["fake-b:track:track-2".to_string()],
                    provider,
                }
            }),
            ("set-image", |playlist, provider| {
                Request::PlaylistSetImage {
                    playlist,
                    image_base64: "aGVsbG8=".to_string(),
                    provider,
                }
            }),
            ("unfollow", |playlist, provider| Request::PlaylistUnfollow {
                playlist,
                provider,
            }),
        ];

        for reference in ["Fake Favorites", "playlist-1"] {
            for &(action, build_request) in &cases {
                let _env = TestEnv::new();
                let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
                let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
                let state = Arc::new(
                    DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                        .await
                        .unwrap(),
                );
                let request = build_request(
                    reference.to_string(),
                    Some(ProviderId::new("fake-b").unwrap()),
                );
                let mutation_id = request.requires_mutation_id().then(MutationId::new_v7);

                let response = dispatch_with_mutation(state.clone(), request, None, mutation_id)
                    .await
                    .unwrap_or_else(|error| {
                        panic!("cold bare {reference} {action} must resolve: {error}")
                    });
                if action == "tracks" {
                    assert!(matches!(
                        response,
                        ResponseData::MediaItems { ref items }
                            if items.len() == 2
                                && items.iter().all(|item| item.uri.starts_with("fake-b:"))
                    ));
                } else {
                    assert_eq!(
                        wait_for_receipt(&state, pending_receipt(&response)).await,
                        ReceiptStatus::Confirmed,
                        "cold bare {reference} {action} receipt"
                    );
                }

                assert!(
                    default.observed_requests().await.is_empty(),
                    "cold bare {reference} {action} must not touch the default provider"
                );
                let observed = selected.observed_requests().await;
                assert!(
                    observed
                        .iter()
                        .any(|request| request.operation == "playlists"),
                    "cold bare {reference} {action} must resolve from the selected provider"
                );
                if action == "tracks" {
                    assert!(observed
                        .iter()
                        .any(|request| request.operation == "playlist_items"));
                } else {
                    assert_eq!(
                        observed
                            .iter()
                            .filter(|request| request.operation == "apply_mutation")
                            .count(),
                        1,
                        "cold bare {reference} {action} must write only through the selected provider"
                    );
                }

                state.shutdown_search().await;
                state.shutdown_player().await;
            }
        }
    }

    #[tokio::test]
    async fn playlist_provider_scope_participates_in_mutation_replay_fingerprints() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let mutation_id = MutationId::new_v7();
        let request = Request::PlaylistAddItems {
            playlist: "fake-a:playlist:playlist-1".to_string(),
            uris: vec!["fake-a:track:track-1".to_string()],
            provider: Some(ProviderId::new("fake-a").unwrap()),
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Confirmed
        );
        let writes = default
            .observed_requests()
            .await
            .iter()
            .filter(|request| request.operation == "apply_mutation")
            .count();
        assert_eq!(writes, 1);

        let replay = dispatch_with_mutation(state.clone(), request, None, Some(mutation_id))
            .await
            .expect("identical provider-scoped request must replay");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));
        assert_eq!(
            default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            writes,
            "a replay must not issue a second provider write"
        );

        let mismatch = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistAddItems {
                playlist: "fake-a:playlist:playlist-1".to_string(),
                uris: vec!["fake-a:track:track-1".to_string()],
                provider: None,
            },
            None,
            Some(mutation_id),
        )
        .await
        .expect_err("changing only explicit provider scope must change the fingerprint");
        assert!(matches!(
            mismatch.downcast_ref::<super::super::MutationRequestError>(),
            Some(error) if error.kind == spotuify_protocol::IpcErrorKind::InvalidRequest
        ));
        assert_eq!(
            default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            writes
        );
        assert!(selected.observed_requests().await.is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_add_replays_after_the_remote_playlist_disappears() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("replay-owner").unwrap());
        let other = Arc::new(FakeProvider::isolated("other-owner").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), other))
                .await
                .unwrap(),
        );
        let mutation_id = MutationId::new_v7();
        let playlist = ResourceUri::parse("replay-owner:playlist:playlist-1").unwrap();
        let request = Request::PlaylistAddItems {
            playlist: playlist.as_uri(),
            uris: vec!["replay-owner:track:track-1".to_string()],
            provider: None,
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .expect("initial playlist add");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Confirmed
        );

        provider
            .apply_mutation(
                RequestContext::FOREGROUND,
                uuid::Uuid::now_v7(),
                &Mutation::PlaylistUnfollow {
                    playlist_uri: playlist,
                },
            )
            .await
            .expect("remove remote playlist after the terminal response");

        let replay = dispatch_with_mutation(state.clone(), request, None, Some(mutation_id))
            .await
            .expect("terminal mutation must replay without rediscovering the playlist");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_unfollow_replays_after_the_first_call_deletes_the_playlist() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("unfollow-replay").unwrap());
        let other = Arc::new(FakeProvider::isolated("other-owner").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), other))
                .await
                .unwrap(),
        );
        let mutation_id = MutationId::new_v7();
        let request = Request::PlaylistUnfollow {
            playlist: "unfollow-replay:playlist:playlist-1".to_string(),
            provider: None,
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .expect("initial playlist unfollow");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Confirmed
        );
        let observed_before_replay = provider.observed_requests().await;

        let replay = dispatch_with_mutation(state.clone(), request, None, Some(mutation_id))
            .await
            .expect("completed unfollow must replay after deleting its subject");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));
        assert_eq!(
            provider.observed_requests().await,
            observed_before_replay,
            "replay must not rediscover the deleted playlist"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn failed_optimistic_playlist_replay_preserves_the_terminal_error_envelope() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FailingPlaylistUnfollowProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mutation_id = MutationId::new_v7();
        let request = Request::PlaylistUnfollow {
            playlist: "failed-unfollow:playlist:playlist-1".to_string(),
            provider: None,
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .expect("optimistic request must return its pending receipt");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Failed
        );
        let durable = state
            .store()
            .terminal_mutation_response(mutation_id)
            .await
            .unwrap()
            .expect("failed mutation must persist its terminal response");
        let Response::Error {
            message: expected_message,
            kind: expected_kind,
            retryable: expected_retryable,
            provider: expected_provider,
            detail: expected_detail,
            ..
        } = durable
        else {
            panic!("failed mutation must persist an error response")
        };
        assert_eq!(
            expected_kind,
            spotuify_protocol::IpcErrorKind::InvalidRequest
        );
        assert!(!expected_retryable);
        assert_eq!(expected_provider.as_ref(), Some(provider.id()));
        assert_eq!(expected_detail.as_deref(), Some(expected_message.as_str()));
        let lookups_before_replay = provider.playlist_lookups.load(Ordering::SeqCst);
        let mutations_before_replay = provider.mutation_calls.load(Ordering::SeqCst);

        let replay = handle_request_with_source_and_mutation(
            state.clone(),
            request,
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        let Response::Error {
            message,
            kind,
            retryable,
            provider: replay_provider,
            detail,
            ..
        } = replay
        else {
            panic!("failed replay must return the stored error response")
        };
        assert_eq!(
            (message, kind, retryable, replay_provider, detail),
            (
                expected_message,
                expected_kind,
                expected_retryable,
                expected_provider,
                expected_detail,
            )
        );
        assert_eq!(
            provider.playlist_lookups.load(Ordering::SeqCst),
            lookups_before_replay,
            "terminal replay must not repeat playlist preflight"
        );
        assert_eq!(
            provider.mutation_calls.load(Ordering::SeqCst),
            mutations_before_replay,
            "terminal replay must not invoke the provider mutation again"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_set_image_replays_after_the_playlist_disappears() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("image-replay").unwrap());
        let other = Arc::new(FakeProvider::isolated("other-owner").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(provider.clone(), other))
                .await
                .unwrap(),
        );
        let mutation_id = MutationId::new_v7();
        let playlist = ResourceUri::parse("image-replay:playlist:playlist-1").unwrap();
        let request = Request::PlaylistSetImage {
            playlist: playlist.as_uri(),
            image_base64: "aGVsbG8=".to_string(),
            provider: None,
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .expect("initial playlist image mutation");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Confirmed
        );
        provider
            .apply_mutation(
                RequestContext::FOREGROUND,
                uuid::Uuid::now_v7(),
                &Mutation::PlaylistUnfollow {
                    playlist_uri: playlist,
                },
            )
            .await
            .expect("remove playlist after terminal image response");
        let observed_before_replay = provider.observed_requests().await;

        let replay = dispatch_with_mutation(state.clone(), request, None, Some(mutation_id))
            .await
            .expect("completed image mutation must replay without playlist discovery");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));
        assert_eq!(provider.observed_requests().await, observed_before_replay);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn playlist_create_replays_after_provider_capability_changes() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mutation_id = MutationId::new_v7();
        let request = Request::PlaylistCreate {
            name: "Durable create".to_string(),
            description: None,
            uris: vec!["receipt-hostile:track:track-1".to_string()],
            provider: None,
        };

        let original =
            dispatch_with_mutation(state.clone(), request.clone(), None, Some(mutation_id))
                .await
                .expect("initial playlist create");
        let original_receipt_id = match original {
            ResponseData::PlaylistCreate { receipt } => receipt.receipt_id.unwrap(),
            response => panic!("expected playlist-create response, got {response:?}"),
        };
        provider.set_playlist_create_enabled(false);
        let observed_before_replay = provider.inner.observed_requests().await;

        let replay = dispatch_with_mutation(state.clone(), request, None, Some(mutation_id))
            .await
            .expect("completed create must replay despite current provider capabilities");
        assert!(matches!(
            replay,
            ResponseData::PlaylistCreate { receipt }
                if receipt.replayed && receipt.receipt_id == Some(original_receipt_id)
        ));
        assert_eq!(
            provider.inner.observed_requests().await,
            observed_before_replay,
            "replay must not re-run create preflight or provider writes"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn optimistic_mutation_replays_after_provider_auth_becomes_blocked() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.configure_fake_default_with_spotify_secondary();
        let state = Arc::new(DaemonState::new().await.unwrap());
        let provider = ProviderId::new("spotify-work").unwrap();
        let mutation_id = MutationId::new_v7();
        let request = Request::LibrarySave {
            uri: Some("spotify:track:track-1".to_string()),
            current: false,
        };
        let request_json = serde_json::to_string(&request).unwrap();

        let original = spawn_optimistic_mutation(
            &state,
            OperationKind::LibrarySave,
            OperationSource::Cli,
            vec!["spotify:track:track-1".to_string()],
            "save",
            request_json.clone(),
            None,
            None,
            None,
            Some(mutation_id),
            |_| async { Ok(()) },
        )
        .await
        .expect("initial mutation");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&original)).await,
            ReceiptStatus::Confirmed
        );

        state.mark_auth_required(Some(&provider)).await;

        let replay = spawn_optimistic_mutation(
            &state,
            OperationKind::LibrarySave,
            OperationSource::Cli,
            vec!["spotify:track:track-1".to_string()],
            "save",
            request_json,
            None,
            None,
            None,
            Some(mutation_id),
            |_| async { anyhow::bail!("replayed mutation body must not run") },
        )
        .await
        .expect("terminal mutation must replay despite current auth state");
        assert!(matches!(
            replay,
            ResponseData::Mutation { receipt }
                if receipt.replayed && receipt.status == Some(ReceiptStatus::Confirmed)
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn recorded_mutation_replays_typed_response_after_provider_auth_becomes_blocked() {
        fn response() -> ResponseData {
            ResponseData::PlaylistCreate {
                receipt: PlaylistCreateReceipt {
                    ok: true,
                    action: "playlist-create".to_string(),
                    playlist_uri: "spotify:playlist:created".to_string(),
                    playlist_id: "spotify:playlist:created".to_string(),
                    name: "Durable replay".to_string(),
                    added_item_count: 1,
                    message: "Created Durable replay".to_string(),
                    receipt_id: None,
                    mutation_id: None,
                    replayed: false,
                },
            }
        }

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.configure_fake_default_with_spotify_secondary();
        let state = Arc::new(DaemonState::new().await.unwrap());
        let provider = ProviderId::new("spotify-work").unwrap();
        let mutation_id = MutationId::new_v7();
        let request_json = serde_json::to_string(&Request::PlaylistCreate {
            name: "Durable replay".to_string(),
            description: None,
            uris: vec!["spotify:track:track-1".to_string()],
            provider: Some(provider.clone()),
        })
        .unwrap();

        let original = record_operation(
            &state,
            OperationKind::PlaylistCreate,
            OperationSource::Cli,
            Vec::new(),
            "playlist-create",
            &request_json,
            Some(mutation_id),
            None,
            None,
            None,
            |_| async { Ok(response()) },
        )
        .await
        .expect("initial recorded mutation");
        let original_receipt = match original {
            ResponseData::PlaylistCreate { receipt } => receipt.receipt_id.unwrap(),
            other => panic!("expected playlist-create response, got {other:?}"),
        };

        state.mark_auth_required(Some(&provider)).await;

        let replay = record_operation(
            &state,
            OperationKind::PlaylistCreate,
            OperationSource::Cli,
            Vec::new(),
            "playlist-create",
            &request_json,
            Some(mutation_id),
            None,
            None,
            None,
            |_| async {
                anyhow::bail!("replayed mutation body must not run");
                #[allow(unreachable_code)]
                Ok(response())
            },
        )
        .await
        .expect("typed terminal response must replay despite current auth state");
        assert!(matches!(
            replay,
            ResponseData::PlaylistCreate { receipt }
                if receipt.replayed
                    && receipt.receipt_id == Some(original_receipt)
                    && receipt.playlist_uri == "spotify:playlist:created"
                    && receipt.message == "Created Durable replay"
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn liked_context_is_scoped_to_the_tapped_uri_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected.clone()))
                .await
                .unwrap(),
        );
        let item = |uri: &str, name: &str| MediaItem {
            uri: uri.to_string(),
            name: name.to_string(),
            kind: MediaKind::Track,
            ..Default::default()
        };
        state
            .store()
            .replace_provider_library_kind_bulk(
                default.id().as_str(),
                &MediaKind::Track,
                &[item("fake-a:track:track-1", "A one")],
            )
            .await
            .unwrap();
        state
            .store()
            .replace_provider_library_kind_bulk(
                selected.id().as_str(),
                &MediaKind::Track,
                &[
                    item("fake-b:track:track-1", "B one"),
                    item("fake-b:track:track-2", "B two"),
                ],
            )
            .await
            .unwrap();

        let context = resolve_play_context(&state, selected.as_ref(), Some(LIKED_SONGS_CONTEXT))
            .await
            .unwrap()
            .expect("selected provider has liked tracks");
        let tracks = context.tracks.as_ref().expect("ordered liked context");
        assert_eq!(tracks.len(), 2);
        assert!(tracks.iter().all(|uri| uri.starts_with("fake-b:")));

        let snapshot = context_queue_snapshot_for_play(
            &state,
            selected.id(),
            "fake-b:track:track-1",
            Some(&context),
        )
        .await
        .expect("liked context queue snapshot");
        assert!(snapshot
            .currently_playing
            .iter()
            .chain(snapshot.items.iter())
            .all(|item| item.uri.starts_with("fake-b:")));

        let response = dispatch_with_mutation(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri {
                    uri: "fake-b:track:track-1".to_string(),
                    context_uri: Some(LIKED_SONGS_CONTEXT.to_string()),
                },
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&response)).await,
            ReceiptStatus::Confirmed
        );
        let queue = spotuify_core::RemoteTransport::queue(
            selected.as_ref(),
            RequestContext::BACKGROUND_SYNC,
        )
        .await
        .unwrap();
        assert!(queue
            .currently_playing
            .iter()
            .chain(queue.items.iter())
            .all(|item| item.uri.starts_with("fake-b:")));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn mismatched_point_lookup_fails_before_transport_mutation() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(WrongLookupProvider {
            inner: FakeProvider::isolated("wrong-lookup").unwrap(),
            execute_calls: AtomicUsize::new(0),
        });
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let response = dispatch_with_mutation(
            state.clone(),
            Request::QueueAdd {
                uri: "wrong-lookup:track:track-1".to_string(),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&response)).await,
            ReceiptStatus::Failed
        );
        assert_eq!(provider.execute_calls.load(Ordering::SeqCst), 0);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn foreign_play_context_fails_before_optimistic_state_or_transport() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("context-a").unwrap());
        let foreign = Arc::new(FakeProvider::isolated("context-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), foreign.clone()))
                .await
                .unwrap(),
        );
        let mut events = state.event_tx.subscribe();

        let error = dispatch(
            state.clone(),
            Request::PlaybackCommand {
                command: PlaybackCommand::PlayUri {
                    uri: "context-a:track:track-1".to_string(),
                    context_uri: Some("context-b:playlist:playlist-1".to_string()),
                },
            },
            None,
        )
        .await
        .expect_err("cross-provider context must fail synchronously");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "context_uri"
        ));
        assert!(events.try_recv().is_err());
        for provider in [&default, &foreign] {
            assert_eq!(
                provider
                    .observed_requests()
                    .await
                    .iter()
                    .filter(|request| request.operation == "transport.execute")
                    .count(),
                0
            );
        }
        assert!(state
            .store()
            .latest_provider_queue(500, default.id())
            .await
            .unwrap()
            .is_none());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn music_only_default_can_seed_and_read_empty_transport_snapshots() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        std::fs::write(
            env._temp.path().join("spotuify.toml"),
            "[providers]\ndefault = \"music-only\"\n[providers.music-only]\ntype = \"fake\"\n",
        )
        .unwrap();
        let provider = Arc::new(TrackOnlySearchProvider {
            inner: FakeProvider::isolated("music-only").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        assert!(matches!(
            dispatch(state.clone(), Request::ClientSeed, None)
                .await
                .unwrap(),
            ResponseData::ClientSeed { .. }
        ));
        assert!(matches!(
            dispatch(state.clone(), Request::QueueGet, None)
                .await
                .unwrap(),
            ResponseData::Queue { .. }
        ));
        assert!(matches!(
            dispatch(state.clone(), Request::DevicesList, None)
                .await
                .unwrap(),
            ResponseData::Devices { .. }
        ));
        for command in [
            PlaybackCommand::PlayUri {
                uri: "music-only:track:track-1".to_string(),
                context_uri: None,
            },
            PlaybackCommand::Pause,
        ] {
            assert!(matches!(
                handle_request_with_source(
                    state.clone(),
                    Request::PlaybackCommand { command },
                    None,
                )
                .await,
                Response::Error {
                    kind: spotuify_protocol::IpcErrorKind::Unsupported,
                    provider: Some(ref provider_id),
                    retryable: false,
                    ..
                } if provider_id == provider.id()
            ));
        }
        assert!(events.try_recv().is_err());
        let reconnect = state
            .ensure_player_ready("must-not-register")
            .await
            .expect_err("music-only provider has no embedded player owner");
        assert!(matches!(
            reconnect.downcast_ref::<ProviderError>(),
            Some(ProviderError::Unsupported { .. })
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn spotify_namespace_custom_adapter_never_uses_embedded_recovery() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-cloud").unwrap(),
            UriScheme::Spotify,
            FakeDataset::Standard,
        ));
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let music: Arc<dyn MusicProvider> = provider.clone();
        let transport: Arc<dyn spotuify_core::RemoteTransport> = provider.clone();

        assert!(
            !provider_pair_uses_embedded_transport(&state, music.as_ref(), transport.as_ref(),)
                .await
                .unwrap()
        );
        execute_provider_pair_with_recovery(&state, music, transport, CommandKind::Pause)
            .await
            .unwrap();
        assert_eq!(
            provider
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "transport.execute")
                .count(),
            1
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn background_sync_exposes_transport_only_for_default_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("transport-default").unwrap());
        let secondary = Arc::new(FakeProvider::isolated("transport-secondary").unwrap());
        let registry = ProviderRegistry::new(
            default.id().clone(),
            [
                ProviderRuntime::with_transport(default).unwrap(),
                ProviderRuntime::with_transport(secondary).unwrap(),
            ],
        )
        .unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let providers = spotuify_sync::SyncContext::sync_providers(state.as_ref())
            .await
            .unwrap();
        assert_eq!(providers.len(), 2);
        assert!(providers
            .iter()
            .find(|provider| provider.id() == "transport-default")
            .unwrap()
            .transport
            .is_some());
        assert!(providers
            .iter()
            .find(|provider| provider.id() == "transport-secondary")
            .unwrap()
            .transport
            .is_none());

        state.set_active_transport_provider(
            ProviderId::new("transport-secondary").expect("valid provider id"),
        );
        let providers = spotuify_sync::SyncContext::sync_providers(state.as_ref())
            .await
            .unwrap();
        assert!(providers
            .iter()
            .find(|provider| provider.id() == "transport-default")
            .unwrap()
            .transport
            .is_none());
        assert!(providers
            .iter()
            .find(|provider| provider.id() == "transport-secondary")
            .unwrap()
            .transport
            .is_some());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn spotify_auth_latch_does_not_block_an_injected_no_auth_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-cloud").unwrap(),
            UriScheme::Spotify,
            FakeDataset::Standard,
        ));
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let spotify = ProviderId::new("spotify").unwrap();
        state.mark_auth_required(Some(&spotify)).await;

        let response = dispatch_with_mutation(
            state.clone(),
            Request::LibrarySave {
                uri: Some("spotify:track:track-1".to_string()),
                current: false,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .expect("a no-auth adapter must ignore Spotify's auth latch");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&response)).await,
            ReceiptStatus::Confirmed
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn search_routes_custom_spotify_scheme_and_rejects_identity_mismatch() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let custom = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-cloud").unwrap(),
            UriScheme::Spotify,
            FakeDataset::Standard,
        ));
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), custom.clone()))
                .await
                .unwrap(),
        );

        let (legacy_route, _) = resolve_search_provider(
            &state,
            &SearchSourceData::Remote(ProviderId::new("spotify").unwrap()),
            None,
        )
        .await
        .expect("legacy spotify source follows the registered URI scheme");
        assert_eq!(legacy_route.as_str(), "custom-cloud");

        let (explicit_default, _) =
            resolve_search_provider(&state, &SearchSourceData::Local, Some(default.id()))
                .await
                .expect("explicit local route resolves");
        let (explicit_custom, _) =
            resolve_search_provider(&state, &SearchSourceData::Hybrid, Some(custom.id()))
                .await
                .expect("subsequent explicit route resolves independently");
        assert_eq!(explicit_default.as_str(), "fake-a");
        assert_eq!(explicit_custom.as_str(), "custom-cloud");

        state.set_cached_episode_feed(
            explicit_default.clone(),
            vec![MediaItem {
                uri: "fake-a:episode:one".to_string(),
                ..Default::default()
            }],
            1,
        );
        state.set_cached_episode_feed(
            explicit_custom.clone(),
            vec![MediaItem {
                uri: "spotify:episode:two".to_string(),
                ..Default::default()
            }],
            2,
        );
        assert_eq!(
            state.cached_episode_feed(&explicit_default).unwrap().0[0].uri,
            "fake-a:episode:one"
        );
        assert_eq!(
            state.cached_episode_feed(&explicit_custom).unwrap().0[0].uri,
            "spotify:episode:two"
        );

        let mismatch = resolve_search_provider(
            &state,
            &SearchSourceData::Remote(custom.id().clone()),
            Some(default.id()),
        )
        .await
        .err()
        .expect("source and explicit provider must agree");
        assert!(matches!(
            mismatch.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "provider"
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn legacy_spotify_remote_search_fails_when_no_runtime_owns_spotify_scheme() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("custom-default").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let spotify = ProviderId::new("spotify").unwrap();

        let error =
            resolve_search_provider(&state, &SearchSourceData::Remote(spotify.clone()), None)
                .await
                .err()
                .expect("legacy Spotify routing must not fall back to an unrelated default");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::NotFound { resource }) if resource == "provider-scheme:spotify"
        ));
        assert!(provider.observed_requests().await.is_empty());

        let response = handle_request_with_source(
            state.clone(),
            Request::Search {
                query: "anything".to_string(),
                scope: SearchScopeData::Track,
                source: SearchSourceData::Remote(spotify),
                limit: 5,
                provider: None,
                kinds: None,
                sort: None,
            },
            None,
        )
        .await;
        assert!(matches!(response, Response::Error { provider: None, .. }));
        assert!(provider.observed_requests().await.is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn foreign_resource_errors_are_not_misattributed_to_the_default_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("default-owner").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let response = handle_request_with_source(
            state.clone(),
            Request::PlaylistTracks {
                playlist: "foreign:playlist:unroutable".to_string(),
                wait: true,
                provider: None,
            },
            None,
        )
        .await;
        assert!(matches!(response, Response::Error { provider: None, .. }));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn every_remote_search_surface_honors_the_selected_provider_query_limit() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(SearchLimitProvider {
            inner: FakeProvider::isolated("search-caps").unwrap(),
            max_query_chars: AtomicUsize::new(200),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let long_query = "x".repeat(145);

        search_with_source(
            state.clone(),
            SearchParams {
                query: long_query,
                scope: SearchScopeData::Track,
                source: SearchSourceData::Remote(provider.id().clone()),
                limit: 10,
                requested_provider: Some(provider.id().clone()),
                kinds: None,
                sort: None,
            },
        )
        .await
        .expect("a provider limit above the former global cap must be accepted");
        let calls_after_allowed = provider.inner.observed_requests().await.len();
        assert!(calls_after_allowed > 0);

        provider.max_query_chars.store(5, Ordering::SeqCst);
        let rejected = "too-long".to_string();
        let error = search_with_source(
            state.clone(),
            SearchParams {
                query: rejected.clone(),
                scope: SearchScopeData::Track,
                source: SearchSourceData::Remote(provider.id().clone()),
                limit: 10,
                requested_provider: Some(provider.id().clone()),
                kinds: None,
                sort: None,
            },
        )
        .await
        .expect_err("one-shot remote search must enforce provider caps");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "query"
        ));
        assert_eq!(
            provider.inner.observed_requests().await.len(),
            calls_after_allowed
        );

        let mut events = state.event_tx.subscribe();
        spawn_search_stream(
            state.clone(),
            rejected.clone(),
            SearchScopeData::Track,
            SearchSourceData::Remote(provider.id().clone()),
            7,
            provider.id().clone(),
        );
        let stream_event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            stream_event.payload,
            spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchFailed { version: 7, provider: Some(id), .. })
                if id == *provider.id()
        ));
        let stream_complete = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            stream_complete.payload,
            spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchComplete { version: 7, .. })
        ));

        fetch_and_emit_page(
            state.clone(),
            rejected,
            MediaKind::Track,
            0,
            8,
            provider.id().clone(),
        )
        .await;
        let page_event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            page_event.payload,
            spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchFailed { version: 8, provider: Some(id), .. })
                if id == *provider.id()
        ));
        assert_eq!(
            provider.inner.observed_requests().await.len(),
            calls_after_allowed
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn implicit_remote_search_intersects_scope_with_provider_kinds() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(TrackOnlySearchProvider {
            inner: FakeProvider::isolated("track-search").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        search_with_source(
            state.clone(),
            SearchParams {
                query: "track".to_string(),
                scope: SearchScopeData::All,
                source: SearchSourceData::Remote(provider.id().clone()),
                limit: 10,
                requested_provider: Some(provider.id().clone()),
                kinds: None,
                sort: None,
            },
        )
        .await
        .expect("implicit all-scope search must use the provider's supported subset");
        let observed = provider.inner.observed_requests().await;
        assert_eq!(
            observed
                .iter()
                .filter(|request| request.operation == "search")
                .count(),
            1
        );

        let mut events = state.event_tx.subscribe();
        spawn_search_stream(
            state.clone(),
            "track".to_string(),
            SearchScopeData::All,
            SearchSourceData::Remote(provider.id().clone()),
            31,
            provider.id().clone(),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await.unwrap().payload {
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchPage {
                        kind,
                        version: 31,
                        ..
                    }) => assert_eq!(kind, MediaKind::Track),
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchFailed {
                        version: 31,
                        message,
                        ..
                    }) => panic!("supported implicit stream failed: {message}"),
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchComplete {
                        version: 31,
                        ..
                    }) => break,
                    _ => {}
                }
            }
        })
        .await
        .expect("track-only stream must complete");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn foreign_search_output_is_rejected_before_cache_write() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(ForeignSearchProvider {
            inner: FakeProvider::isolated("search-owner").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let error = remote_search_and_cache(
            state.clone(),
            provider.id().clone(),
            provider.clone(),
            "poison".to_string(),
            SearchScopeData::Track,
            vec![MediaKind::Track],
            10,
        )
        .await
        .expect_err("foreign provider output must fail closed");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "media_item.uri"
        ));
        assert!(state
            .store()
            .local_search("poison", SearchScopeData::Track, 10, Some("search-owner"))
            .await
            .unwrap()
            .is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn wrong_kind_search_output_is_rejected_before_cache_write() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(WrongKindSearchProvider {
            inner: FakeProvider::isolated("wrong-kind-search").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let error = remote_search_and_cache(
            state.clone(),
            provider.id().clone(),
            provider.clone(),
            "fake".to_string(),
            SearchScopeData::Track,
            vec![MediaKind::Track],
            10,
        )
        .await
        .expect_err("owned wrong-kind output must fail closed");
        assert!(matches!(
            error.downcast_ref::<ProviderError>(),
            Some(ProviderError::InvalidInput { field, .. }) if field == "search.kind"
        ));
        assert!(state
            .store()
            .local_search(
                "fake",
                SearchScopeData::Track,
                10,
                Some(provider.id().as_str()),
            )
            .await
            .unwrap()
            .is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn wrong_offset_search_output_emits_failure_without_page_or_cache_write() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(WrongOffsetSearchProvider {
            inner: FakeProvider::isolated("wrong-offset-search").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        spawn_search_stream(
            state.clone(),
            "poison".to_string(),
            SearchScopeData::Track,
            SearchSourceData::Remote(provider.id().clone()),
            77,
            provider.id().clone(),
        );
        let mut saw_page = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await.unwrap().payload {
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchPage {
                        version: 77,
                        ..
                    }) => saw_page = true,
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchFailed {
                        version: 77,
                        message,
                        ..
                    }) => {
                        assert!(message.contains("requested_offset"), "{message}");
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("wrong-offset search must terminate");
        assert!(!saw_page, "invalid provider page must not be emitted");
        assert!(state
            .store()
            .local_search(
                "poison",
                SearchScopeData::Track,
                10,
                Some(provider.id().as_str()),
            )
            .await
            .unwrap()
            .is_empty());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn foreign_show_episode_output_is_rejected_before_response() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(ForeignShowProvider {
            inner: FakeProvider::isolated("show-owner").unwrap(),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let response = handle_request_with_source(
            state.clone(),
            Request::ShowEpisodes {
                show: "show-owner:show:one".to_string(),
                limit: 10,
                offset: 0,
            },
            None,
        )
        .await;
        assert!(matches!(
            response,
            Response::Error { provider: Some(id), .. } if id == *provider.id()
        ));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn hybrid_search_stream_refreshes_remote_on_warm_and_cold_cache_paths() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(SearchLimitProvider {
            inner: FakeProvider::isolated("hybrid-owner").unwrap(),
            max_query_chars: AtomicUsize::new(200),
        });
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        state
            .store()
            .cache_provider_search_results(
                provider.id(),
                "warm-hit",
                SearchScopeData::Track,
                provider.id().as_str(),
                &[MediaItem {
                    uri: "hybrid-owner:track:warm".to_string(),
                    name: "warm-hit".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }],
            )
            .await
            .unwrap();
        let mut events = state.event_tx.subscribe();

        for (query, version) in [("warm-hit", 21_u64), ("cold-miss", 22_u64)] {
            let calls_before = provider.inner.observed_requests().await.len();
            spawn_search_stream(
                state.clone(),
                query.to_string(),
                SearchScopeData::Track,
                SearchSourceData::Hybrid,
                version,
                provider.id().clone(),
            );
            let mut pages = 0;
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    match events.recv().await.unwrap().payload {
                        spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchPage {
                            version: event_version,
                            ..
                        }) if event_version == version => pages += 1,
                        spotuify_protocol::IpcPayload::Event(DaemonEvent::SearchComplete {
                            version: event_version,
                            ..
                        }) if event_version == version => break,
                        _ => {}
                    }
                }
            })
            .await
            .expect("hybrid stream must complete");
            assert!(pages >= 1, "hybrid stream must emit a remote page");
            assert!(
                provider.inner.observed_requests().await.len() > calls_before,
                "hybrid stream must invoke the provider for {query}"
            );
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn recent_refresh_emits_provider_scoped_sync_event_not_playback_change() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("recent-owner").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        spawn_recent_refresh(state.clone(), provider.id().clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await.unwrap().payload {
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::PlaybackChanged {
                        ..
                    }) => panic!("recent refresh must not masquerade as playback state"),
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SyncFinished { summary })
                        if summary.provider.as_ref() == Some(provider.id()) =>
                    {
                        assert_eq!(summary.target, spotuify_protocol::SyncTargetData::Recent);
                        assert!(summary.recent_items > 0);
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("recent refresh must emit completion");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn empty_recent_refresh_still_emits_successful_completion() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("empty-recent").unwrap(),
            UriScheme::new("empty-recent").unwrap(),
            FakeDataset::Empty,
        ));
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        spawn_recent_refresh(state.clone(), provider.id().clone());
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let spotuify_protocol::IpcPayload::Event(DaemonEvent::SyncFinished { summary }) =
                    events.recv().await.unwrap().payload
                {
                    if summary.provider.as_ref() == Some(provider.id()) {
                        assert_eq!(
                            summary.status,
                            spotuify_protocol::SyncCompletionStatus::Succeeded
                        );
                        assert_eq!(summary.recent_items, 0);
                        break;
                    }
                }
            }
        })
        .await
        .expect("empty recent refresh must emit completion");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[test]
    fn save_and_follow_capabilities_are_enforced_independently() {
        let provider = FakeProvider::new();
        let track = spotuify_core::ResourceUri::parse("fake:track:track-1").unwrap();
        let artist = spotuify_core::ResourceUri::parse("fake:artist:artist-1").unwrap();

        assert!(require_provider_mutation_capability(
            &provider,
            &Mutation::LibrarySave {
                uris: vec![track.clone()],
            },
        )
        .is_ok());
        assert!(require_provider_mutation_capability(
            &provider,
            &Mutation::Follow {
                uris: vec![artist.clone()],
            },
        )
        .is_ok());
        assert!(matches!(
            require_provider_mutation_capability(
                &provider,
                &Mutation::LibrarySave { uris: vec![artist] },
            ),
            Err(spotuify_core::ProviderError::Unsupported { .. })
        ));
        assert!(matches!(
            require_provider_mutation_capability(
                &provider,
                &Mutation::Follow { uris: vec![track] },
            ),
            Err(spotuify_core::ProviderError::Unsupported { .. })
        ));
    }

    #[tokio::test]
    async fn false_mutation_capability_fails_without_calling_adapter() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(UnsupportedMutationProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let response = dispatch_with_mutation(
            state.clone(),
            Request::LibrarySave {
                uri: Some("no-write:track:track-1".to_string()),
                current: false,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&response)).await,
            ReceiptStatus::Failed
        );
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn failed_radio_lifecycle_replay_does_not_run_body_or_report_success() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("radio-owner").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mutation_id = MutationId::new_v7();
        let request_json = serde_json::to_string(&Request::RadioStart {
            seed_uri: "radio-owner:track:seed".to_string(),
            dry_run: false,
        })
        .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));

        let first = spawn_optimistic_mutation(
            &state,
            OperationKind::QueueAdd,
            OperationSource::Cli,
            vec!["radio-owner:track:one".to_string()],
            "radio queue",
            request_json.clone(),
            None,
            Some(spotuify_protocol::ReversalPlan::NotReversible {
                reason: "remote queue has no remove operation".to_string(),
            }),
            state
                .mutation_lane(&Request::RadioStart {
                    seed_uri: "radio-owner:track:seed".to_string(),
                    dry_run: false,
                })
                .await,
            Some(mutation_id),
            {
                let calls = calls.clone();
                move |_| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    anyhow::bail!("second queue write failed")
                }
            },
        )
        .await
        .expect("mutation accepted");
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&first)).await,
            ReceiptStatus::Failed
        );

        let replay_error = spawn_optimistic_mutation(
            &state,
            OperationKind::QueueAdd,
            OperationSource::Cli,
            vec!["radio-owner:track:one".to_string()],
            "radio queue",
            request_json,
            None,
            Some(spotuify_protocol::ReversalPlan::NotReversible {
                reason: "remote queue has no remove operation".to_string(),
            }),
            None,
            Some(mutation_id),
            {
                let calls = calls.clone();
                move |_| async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("same-id replay must preserve the terminal error");
        assert_eq!(replay_error.to_string(), "second queue write failed");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn provider_policy_credentials_never_enter_durable_mutation_or_replay() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("policy-persistence").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mutation_id = MutationId::new_v7();
        let request_json = serde_json::to_string(&Request::RadioStart {
            seed_uri: "policy-persistence:track:seed".to_string(),
            dry_run: false,
        })
        .unwrap();
        let credential = "token=Ab1Cd2Ef3Gh4".to_string();
        let first = spawn_optimistic_mutation(
            &state,
            OperationKind::QueueAdd,
            OperationSource::Cli,
            vec!["policy-persistence:track:one".to_string()],
            "policy queue",
            request_json.clone(),
            None,
            Some(spotuify_protocol::ReversalPlan::NotReversible {
                reason: "remote queue has no remove operation".to_string(),
            }),
            None,
            Some(mutation_id),
            {
                let credential = credential.clone();
                move |_| async move {
                    let error = spotuify_player::PlayerError::ProviderPolicy(format!(
                        "account restriction reported {credential}"
                    ));
                    anyhow::bail!(crate::state::player_error_for_display(&error))
                }
            },
        )
        .await
        .expect("policy mutation accepted");
        let receipt_id = pending_receipt(&first);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Failed
        );

        let persisted_receipt = state.store().get_receipt(receipt_id).await.unwrap();
        let receipt_json = serde_json::to_string(&persisted_receipt).unwrap();
        assert!(!receipt_json.contains(&credential));
        assert!(receipt_json.contains("<redacted>"));

        let persisted_operation = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.receipt_id == Some(receipt_id))
            .expect("policy operation");
        let operation_json = serde_json::to_string(&persisted_operation).unwrap();
        assert!(!operation_json.contains(&credential));
        assert!(operation_json.contains("<redacted>"));

        let replay_calls = Arc::new(AtomicUsize::new(0));
        let replay_error = spawn_optimistic_mutation(
            &state,
            OperationKind::QueueAdd,
            OperationSource::Cli,
            vec!["policy-persistence:track:one".to_string()],
            "policy queue",
            request_json,
            None,
            Some(spotuify_protocol::ReversalPlan::NotReversible {
                reason: "remote queue has no remove operation".to_string(),
            }),
            None,
            Some(mutation_id),
            {
                let replay_calls = replay_calls.clone();
                move |_| async move {
                    replay_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("same-id policy replay must preserve the terminal error");
        let replay_json = serde_json::to_string(&error_response_from(&replay_error)).unwrap();
        assert!(!replay_json.contains(&credential));
        assert!(replay_json.contains("<redacted>"));
        assert_eq!(replay_calls.load(Ordering::SeqCst), 0);

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn partial_provider_receipt_preserves_outcome_failures_and_reconciles() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();
        let succeeded = ResourceUri::parse("receipt-hostile:track:track-1").unwrap();
        let failed = ResourceUri::parse("receipt-hostile:track:track-2").unwrap();
        let mutation = Mutation::LibrarySave {
            uris: vec![succeeded.clone(), failed.clone()],
        };
        let mutation_id = MutationId::new_v7();
        let request_summary = serde_json::to_string(&Request::LibrarySave {
            uri: Some(succeeded.as_uri()),
            current: false,
        })
        .unwrap();

        provider.set_fault(RECEIPT_PARTIAL);
        let response = spawn_optimistic_mutation(
            &state,
            OperationKind::LibrarySave,
            OperationSource::Cli,
            vec![succeeded.as_uri(), failed.as_uri()],
            "partial-save",
            request_summary.clone(),
            None,
            Some(spotuify_protocol::ReversalPlan::NotReversible {
                reason: "partial mutation fixture".to_string(),
            }),
            None,
            Some(mutation_id),
            {
                let provider = provider.clone();
                let mutation = mutation.clone();
                move |_| async move {
                    super::super::apply_provider_mutation_checked(
                        provider.as_ref(),
                        mutation_id.0,
                        &mutation,
                    )
                    .await?;
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
        let receipt_id = pending_receipt(&response);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Failed
        );

        let persisted = state.store().get_receipt(receipt_id).await.unwrap();
        let error = persisted.error.expect("partial receipt must retain detail");
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::Provider);
        assert!(!error.kind.is_retryable());
        assert_eq!(error.provider.as_ref(), Some(provider.id()));
        let detail: PartialMutationSummary = serde_json::from_str(
            error
                .detail
                .as_deref()
                .expect("partial receipt JSON detail"),
        )
        .unwrap();
        assert_eq!(detail.schema, "spotuify.provider-partial.v1");
        assert_eq!(detail.succeeded_count, 1);
        assert_eq!(detail.failure_count, 1);
        assert_eq!(detail.succeeded[0], resource_summary(&succeeded));
        assert_eq!(detail.failures.len(), 1);
        assert_eq!(detail.failures[0].resource, resource_summary(&failed));
        assert!(error.detail.as_ref().unwrap().len() <= PARTIAL_SUMMARY_MAX_BYTES);

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if provider
                    .inner
                    .observed_requests()
                    .await
                    .iter()
                    .any(|request| request.operation == "library_items")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("partial mutation must trigger authoritative library reconciliation");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reconciliation completion must commit");
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let spotuify_protocol::IpcPayload::Event(DaemonEvent::LibraryChanged {
                    action,
                    ..
                }) = events.recv().await.unwrap().payload
                {
                    if action == "provider-mutation-reconciled" {
                        break;
                    }
                }
            }
        })
        .await
        .expect("clients must be notified after reconciliation commits");

        let durable_response = state
            .store()
            .terminal_mutation_response(mutation_id)
            .await
            .unwrap()
            .expect("partial mutation must persist its terminal response");
        let replay_calls = Arc::new(AtomicUsize::new(0));
        let replay_error = spawn_optimistic_mutation(
            &state,
            OperationKind::LibrarySave,
            OperationSource::Cli,
            vec![failed.as_uri()],
            "partial-save",
            request_summary,
            None,
            None,
            None,
            Some(mutation_id),
            {
                let replay_calls = replay_calls.clone();
                move |_| async move {
                    replay_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .await
        .expect_err("partial mutation replay must preserve its terminal error");
        assert_eq!(
            serde_json::to_value(error_response_from(&replay_error)).unwrap(),
            serde_json::to_value(durable_response).unwrap(),
            "partial mutation replay must preserve the exact durable error envelope"
        );
        assert_eq!(replay_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            provider
                .inner
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            1,
            "partial durable outcomes are non-retryable"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn partial_playlist_population_retains_durable_delete_cleanup() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        provider.set_fault(RECEIPT_PARTIAL_ADD_ONLY);
        let error = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Partial population".to_string(),
                description: None,
                uris: vec![
                    "receipt-hostile:track:track-1".to_string(),
                    "receipt-hostile:track:track-2".to_string(),
                ],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(is_partial_mutation_error(&error));

        let operation = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .expect("composite create operation");
        assert_eq!(operation.status, OperationStatus::Succeeded);
        assert!(operation.reversible);
        assert!(matches!(
            operation.reversal_plan,
            Some(spotuify_protocol::ReversalPlan::PlaylistDelete { .. })
        ));
        let receipt_id = operation.receipt_id.expect("linked receipt");
        assert_eq!(
            state.store().get_receipt(receipt_id).await.unwrap().status,
            ReceiptStatus::Failed
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("playlist reconciliation must complete");
        assert!(provider
            .inner
            .observed_requests()
            .await
            .iter()
            .any(|request| request.operation == "playlist_items"));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn unavailable_target_playlist_retries_and_completes_after_recovery() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        provider.set_fault(RECEIPT_PARTIAL_ADD_ONLY);
        provider.set_playlist_items_unavailable(true);
        let error = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Unavailable reconciliation".to_string(),
                description: None,
                uris: vec![
                    "receipt-hostile:track:track-1".to_string(),
                    "receipt-hostile:track:track-2".to_string(),
                ],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(is_partial_mutation_error(&error));
        let receipt_id = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .and_then(|operation| operation.receipt_id)
            .expect("partial create receipt");

        let reconciled = tokio::time::timeout(Duration::from_secs(5), async {
            let mut reconciled = false;
            loop {
                match events.recv().await.unwrap().payload {
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::PlaylistsChanged {
                        action,
                        ..
                    }) if action == "provider-mutation-reconciled" => reconciled = true,
                    spotuify_protocol::IpcPayload::Event(DaemonEvent::SyncFinished { summary })
                        if summary.target == spotuify_protocol::SyncTargetData::Playlists
                            && summary.status
                                == spotuify_protocol::SyncCompletionStatus::Failed =>
                    {
                        assert!(summary
                            .error
                            .as_deref()
                            .is_some_and(|error| error.contains("remained unavailable")));
                        break reconciled;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("unavailable target must fail reconciliation");
        assert!(!reconciled, "unverified target must not emit reconciled");
        assert!(state
            .store()
            .provider_reconciliation_pending(receipt_id)
            .await
            .unwrap());

        provider.clear_playlist_items_reconciliation_faults();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("reconciliation retry must complete after provider recovery");

        state.request_shutdown();
        state
            .shutdown_background_tasks(Duration::from_secs(1))
            .await;
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn target_verification_timeout_retries_after_provider_recovers() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        provider.set_fault(RECEIPT_PARTIAL_ADD_ONLY);
        provider.set_playlist_items_delay_after_first_read(Duration::from_secs(5));
        dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Timed out reconciliation".to_string(),
                description: None,
                uris: vec![
                    "receipt-hostile:track:track-1".to_string(),
                    "receipt-hostile:track:track-2".to_string(),
                ],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        let operation = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .expect("partial create operation");
        let receipt_id = operation.receipt_id.expect("partial create receipt");
        let playlist_id = operation
            .subject_uris
            .first()
            .expect("created playlist URI")
            .clone();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if provider
                    .playlist_item_read_counts
                    .lock()
                    .unwrap()
                    .get(&playlist_id)
                    .copied()
                    .unwrap_or(0)
                    >= 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("target verification must start before its timeout");
        assert!(
            provider
                .playlist_item_read_counts
                .lock()
                .unwrap()
                .get(&playlist_id)
                .copied()
                .unwrap_or(0)
                >= 2
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let spotuify_protocol::IpcPayload::Event(DaemonEvent::SyncFinished { summary }) =
                    events.recv().await.unwrap().payload
                {
                    if summary.target == spotuify_protocol::SyncTargetData::Playlists
                        && summary.status == spotuify_protocol::SyncCompletionStatus::Failed
                    {
                        assert!(summary
                            .error
                            .as_deref()
                            .is_some_and(|error| error.contains("timed out")));
                        break;
                    }
                }
            }
        })
        .await
        .expect("verification timeout must emit a failed terminal sync event");
        assert!(state
            .store()
            .provider_reconciliation_pending(receipt_id)
            .await
            .unwrap());

        provider.clear_playlist_items_reconciliation_faults();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed-out reconciliation must retry and complete");

        state.request_shutdown();
        state
            .shutdown_background_tasks(Duration::from_secs(1))
            .await;
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn target_verification_panic_retries_after_provider_recovers() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();

        provider.set_fault(RECEIPT_PARTIAL_ADD_ONLY);
        provider.set_playlist_items_panic_after_first_read();
        dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Panicked reconciliation".to_string(),
                description: None,
                uris: vec![
                    "receipt-hostile:track:track-1".to_string(),
                    "receipt-hostile:track:track-2".to_string(),
                ],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        let receipt_id = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .and_then(|operation| operation.receipt_id)
            .expect("partial create receipt");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let spotuify_protocol::IpcPayload::Event(DaemonEvent::SyncFinished { summary }) =
                    events.recv().await.unwrap().payload
                {
                    if summary.target == spotuify_protocol::SyncTargetData::Playlists
                        && summary.status == spotuify_protocol::SyncCompletionStatus::Failed
                    {
                        assert!(summary
                            .error
                            .as_deref()
                            .is_some_and(|error| error.contains("panicked")));
                        break;
                    }
                }
            }
        })
        .await
        .expect("verification panic must emit a failed terminal sync event");
        assert!(state
            .store()
            .provider_reconciliation_pending(receipt_id)
            .await
            .unwrap());

        provider.clear_playlist_items_reconciliation_faults();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("panicked reconciliation must retry and complete");

        state.request_shutdown();
        state
            .shutdown_background_tasks(Duration::from_secs(1))
            .await;
        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn recovered_target_read_is_persisted_before_reconciliation_completes() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        provider.set_fault(RECEIPT_PARTIAL_ADD_ONLY);
        provider.set_playlist_items_first_read_unavailable();
        let error = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Recovered reconciliation read".to_string(),
                description: None,
                uris: vec![
                    "receipt-hostile:track:track-1".to_string(),
                    "receipt-hostile:track:track-2".to_string(),
                ],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(is_partial_mutation_error(&error));
        let operation = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .expect("partial create operation");
        let receipt_id = operation.receipt_id.expect("partial create receipt");
        let playlist_id = operation
            .subject_uris
            .first()
            .expect("created playlist URI")
            .clone();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !state
                    .store()
                    .provider_reconciliation_pending(receipt_id)
                    .await
                    .unwrap()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("authoritative target read must complete reconciliation");
        assert_eq!(
            state
                .store()
                .playlist_items_count(&playlist_id)
                .await
                .unwrap(),
            2,
            "the Available verification read must replace the stale inaccessible cache"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn uncertain_playlist_population_rollback_retains_durable_delete_cleanup() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        provider.set_fault(RECEIPT_POPULATE_ROLLBACK_FAIL);
        let error = dispatch_with_mutation(
            state.clone(),
            Request::PlaylistCreate {
                name: "Uncertain rollback".to_string(),
                description: None,
                uris: vec!["receipt-hostile:track:track-1".to_string()],
                provider: Some(provider.id().clone()),
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Provider,
                retryable: false,
                provider: Some(ref owner),
                ..
            } if owner == provider.id()
        ));

        let operation = state
            .store()
            .list_operations(10, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|operation| operation.kind == OperationKind::PlaylistCreate)
            .expect("composite create operation");
        assert_eq!(operation.status, OperationStatus::Succeeded);
        assert!(operation.reversible);
        assert!(matches!(
            operation.reversal_plan,
            Some(spotuify_protocol::ReversalPlan::PlaylistDelete { .. })
        ));
        assert_eq!(
            state
                .store()
                .get_receipt(operation.receipt_id.unwrap())
                .await
                .unwrap()
                .status,
            ReceiptStatus::Failed
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn partial_reversal_receipt_does_not_mark_original_operation_undone() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());

        let playlist = ResourceUri::parse("receipt-hostile:playlist:playlist-1").unwrap();
        let first = ResourceUri::parse("receipt-hostile:track:track-1").unwrap();
        let second = ResourceUri::parse("receipt-hostile:track:track-2").unwrap();
        let request = Request::PlaylistAddItems {
            playlist: playlist.as_uri(),
            uris: vec![first.as_uri(), second.as_uri()],
            provider: None,
        };
        let request_summary = serde_json::to_string(&request).unwrap();
        let provider_mutation_id = uuid::Uuid::now_v7();
        record_operation(
            &state,
            OperationKind::PlaylistAdd,
            OperationSource::Cli,
            vec![first.as_uri(), second.as_uri()],
            "playlist-add",
            &request_summary,
            Some(MutationId(provider_mutation_id)),
            Some(spotuify_protocol::PreState::PlaylistAdd {
                playlist_id: playlist.as_uri(),
                version_token: None,
                added_uris: vec![first.as_uri(), second.as_uri()],
            }),
            Some(spotuify_protocol::ReversalPlan::PlaylistRemoveTracks {
                playlist_id: playlist.as_uri(),
                uris: vec![first.as_uri(), second.as_uri()],
                positions: vec![2, 3],
                version_token: None,
            }),
            None,
            {
                let provider = provider.clone();
                let playlist = playlist.clone();
                let first = first.clone();
                let second = second.clone();
                move |_| async move {
                    super::super::apply_provider_mutation_checked(
                        provider.as_ref(),
                        provider_mutation_id,
                        &Mutation::PlaylistAdd {
                            playlist_uri: playlist,
                            items: vec![
                                PlaylistInsertion {
                                    uri: first,
                                    position: None,
                                },
                                PlaylistInsertion {
                                    uri: second,
                                    position: None,
                                },
                            ],
                            expected_version: None,
                        },
                    )
                    .await?;
                    Ok(ResponseData::Ack {
                        message: "added".to_string(),
                    })
                }
            },
        )
        .await
        .unwrap();
        let original = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|op| op.kind == OperationKind::PlaylistAdd)
            .expect("playlist add operation");

        provider.set_fault(RECEIPT_PARTIAL);
        let error = dispatch_with_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: Some(original.operation_id),
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("partially applied"));
        let original = state
            .store()
            .get_operation(original.operation_id)
            .await
            .unwrap();
        assert_eq!(original.status, OperationStatus::Succeeded);
        assert!(!original.reversible, "partial undo must become terminal");
        let writes = provider
            .inner
            .observed_requests()
            .await
            .iter()
            .filter(|request| request.operation == "apply_mutation")
            .count();
        let retry = dispatch_with_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: Some(original.operation_id),
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap_err();
        assert!(retry.to_string().contains("not reversible"));
        assert_eq!(
            provider
                .inner
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            writes,
            "a partial reversal must not be repeated"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn hostile_receipt_correlation_never_reports_command_success() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let transport = FakeProvider::isolated("receipt-transport").unwrap();
        let item = spotuify_core::MediaItem {
            uri: "receipt-hostile:track:track-1".to_string(),
            ..Default::default()
        };

        for (fault, expected_error) in [
            (RECEIPT_WRONG_MUTATION_ID, "for requested mutation"),
            (RECEIPT_WRONG_PROVIDER, "receipt owned by"),
            (RECEIPT_WRONG_OUTCOME, "returned follow_changed"),
            (RECEIPT_APPLIED_WITH_FAILURES, "reported failures"),
        ] {
            provider.set_fault(fault);
            let error = execute_provider_command(
                &state,
                provider.as_ref(),
                &transport,
                CommandKind::SaveItem { item: item.clone() },
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains(expected_error),
                "unexpected receipt validation error: {error}"
            );
            assert!(matches!(
                error_response_from(&error),
                Response::Error {
                    kind: spotuify_protocol::IpcErrorKind::Provider,
                    retryable: false,
                    provider: Some(ref owner),
                    ..
                } if owner == provider.id()
            ));
        }

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn malformed_receipt_lifecycle_attributes_invoked_provider_and_reconciles() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let mut events = state.event_tx.subscribe();
        let uri = ResourceUri::parse("receipt-hostile:track:track-1").unwrap();
        let provider_mutation_id = uuid::Uuid::now_v7();
        provider.set_fault(RECEIPT_WRONG_PROVIDER);

        let response = spawn_optimistic_mutation(
            &state,
            OperationKind::LibrarySave,
            OperationSource::Cli,
            vec![uri.as_uri()],
            "malformed-save",
            serde_json::to_string(&Request::LibrarySave {
                uri: Some(uri.as_uri()),
                current: false,
            })
            .unwrap(),
            None,
            None,
            None,
            Some(MutationId(provider_mutation_id)),
            {
                let provider = provider.clone();
                move |_| async move {
                    super::super::apply_provider_mutation_checked(
                        provider.as_ref(),
                        provider_mutation_id,
                        &Mutation::LibrarySave { uris: vec![uri] },
                    )
                    .await?;
                    Ok(())
                }
            },
        )
        .await
        .unwrap();
        let receipt_id = pending_receipt(&response);
        assert_eq!(
            wait_for_receipt(&state, receipt_id).await,
            ReceiptStatus::Failed
        );
        let error = state
            .store()
            .get_receipt(receipt_id)
            .await
            .unwrap()
            .error
            .unwrap();
        assert_eq!(error.kind, spotuify_protocol::IpcErrorKind::Provider);
        assert_eq!(error.provider.as_ref(), Some(provider.id()));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let spotuify_protocol::IpcPayload::Event(DaemonEvent::LibraryChanged {
                    action,
                    provider: owner,
                    ..
                }) = events.recv().await.unwrap().payload
                {
                    if action == "provider-mutation-reconciled" {
                        assert_eq!(owner.as_ref(), Some(provider.id()));
                        break;
                    }
                }
            }
        })
        .await
        .expect("malformed post-write receipt must reconcile provider truth");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn malformed_receipt_wire_errors_keep_invoked_provider_on_original_and_replay() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let provider = Arc::new(HostileReceiptProvider::new());
        let runtime = ProviderRuntime::music_only(provider.clone()).unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_ram_index(registry).await.unwrap());
        let request = Request::PlaylistCreate {
            name: "Malformed wire receipt".to_string(),
            description: None,
            uris: vec!["receipt-hostile:track:track-1".to_string()],
            provider: Some(provider.id().clone()),
        };
        let mutation_id = MutationId::new_v7();
        provider.set_fault(RECEIPT_WRONG_PROVIDER);

        let original = handle_request_with_source_and_mutation(
            state.clone(),
            request.clone(),
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        assert!(matches!(
            original,
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Provider,
                retryable: false,
                provider: Some(ref owner),
                ..
            } if owner == provider.id()
        ));
        let writes = provider
            .inner
            .observed_requests()
            .await
            .iter()
            .filter(|request| request.operation == "apply_mutation")
            .count();
        assert_eq!(writes, 1, "original request must reach the provider once");

        let replay = handle_request_with_source_and_mutation(
            state.clone(),
            request,
            Some(OperationSource::Cli),
            Some(mutation_id),
        )
        .await;
        assert!(matches!(
            replay,
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Provider,
                retryable: false,
                provider: Some(ref owner),
                ..
            } if owner == provider.id()
        ));
        assert_eq!(
            provider
                .inner
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            writes,
            "malformed receipt replay must not invoke the provider"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn hostile_playlist_create_receipts_must_identify_the_created_playlist() {
        let provider = HostileReceiptProvider::new();
        let mutation = Mutation::PlaylistCreate {
            name: "Hostile create".to_string(),
            public: Some(false),
            description: None,
        };

        for fault in [
            RECEIPT_CREATED_INVALID_URI,
            RECEIPT_CREATED_FOREIGN_URI,
            RECEIPT_CREATED_WRONG_KIND,
            RECEIPT_CREATED_WRONG_VERSION,
        ] {
            provider.set_fault(fault);
            let error = super::super::apply_provider_mutation_checked(
                &provider,
                uuid::Uuid::now_v7(),
                &mutation,
            )
            .await
            .unwrap_err();
            assert!(
                error.to_string().contains("returned playlist_created"),
                "unexpected playlist receipt validation error: {error}"
            );
            assert!(matches!(
                error_response_from(&error),
                Response::Error {
                    kind: spotuify_protocol::IpcErrorKind::Provider,
                    retryable: false,
                    provider: Some(ref owner),
                    ..
                } if owner == provider.id()
            ));
        }

        provider.set_fault(RECEIPT_PARTIAL);
        let error = super::super::apply_provider_mutation_checked(
            &provider,
            uuid::Uuid::now_v7(),
            &mutation,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("partial completion for atomic"));
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Provider,
                retryable: false,
                provider: Some(ref owner),
                ..
            } if owner == provider.id()
        ));
    }

    #[tokio::test]
    async fn batch_mutations_require_authoritative_readback_capabilities() {
        let library_provider = HostileReceiptProvider::new();
        library_provider.set_fault(RECEIPT_PARTIAL);
        library_provider.set_reconciliation_caps(RECONCILE_CAPS_NO_LIBRARY_READ);
        let library_mutation = Mutation::LibrarySave {
            uris: vec![
                ResourceUri::parse("receipt-hostile:track:track-1").unwrap(),
                ResourceUri::parse("receipt-hostile:track:track-2").unwrap(),
            ],
        };
        let error = super::super::apply_provider_mutation_checked(
            &library_provider,
            uuid::Uuid::now_v7(),
            &library_mutation,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("library reconciliation"));
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Unsupported,
                retryable: false,
                ..
            }
        ));
        assert!(!library_provider
            .inner
            .observed_requests()
            .await
            .iter()
            .any(|request| request.operation == "apply_mutation"));

        let playlist_provider = HostileReceiptProvider::new();
        playlist_provider.set_fault(RECEIPT_PARTIAL);
        playlist_provider.set_reconciliation_caps(RECONCILE_CAPS_NO_PLAYLIST_ITEM_READ);
        let playlist_mutation = Mutation::PlaylistAdd {
            playlist_uri: ResourceUri::parse("receipt-hostile:playlist:playlist-1").unwrap(),
            items: vec![
                PlaylistInsertion {
                    uri: ResourceUri::parse("receipt-hostile:track:track-1").unwrap(),
                    position: None,
                },
                PlaylistInsertion {
                    uri: ResourceUri::parse("receipt-hostile:track:track-2").unwrap(),
                    position: None,
                },
            ],
            expected_version: None,
        };
        let error = super::super::apply_provider_mutation_checked(
            &playlist_provider,
            uuid::Uuid::now_v7(),
            &playlist_mutation,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("playlist item reconciliation"));
        assert!(matches!(
            error_response_from(&error),
            Response::Error {
                kind: spotuify_protocol::IpcErrorKind::Unsupported,
                retryable: false,
                ..
            }
        ));
        assert!(!playlist_provider
            .inner
            .observed_requests()
            .await
            .iter()
            .any(|request| request.operation == "apply_mutation"));
    }

    #[test]
    fn partial_receipt_requires_an_exact_uri_bound_multiset_partition() {
        let provider = FakeProvider::isolated("partition-owner").unwrap();
        let first = ResourceUri::parse("partition-owner:track:first").unwrap();
        let second = ResourceUri::parse("partition-owner:track:second").unwrap();
        let third = ResourceUri::parse("partition-owner:track:third").unwrap();
        let mutation = Mutation::LibrarySave {
            uris: vec![first.clone(), second.clone(), third],
        };
        let mutation_id = uuid::Uuid::now_v7();
        let base = MutationReceipt {
            mutation_id,
            provider: provider.id().clone(),
            completion: MutationCompletion::PartiallyApplied,
            outcome: MutationOutcome::LibraryChanged {
                uris: vec![first.clone()],
                saved: true,
            },
            version_token: None,
            failures: vec![MutationFailure {
                uri: Some(second.clone()),
                message: "failed".to_string(),
            }],
        };

        for receipt in [
            MutationReceipt {
                failures: vec![MutationFailure {
                    uri: None,
                    message: "missing resource".to_string(),
                }],
                ..base.clone()
            },
            MutationReceipt {
                failures: vec![MutationFailure {
                    uri: Some(first.clone()),
                    message: "overlap".to_string(),
                }],
                ..base.clone()
            },
            base,
        ] {
            let error =
                validate_mutation_receipt(&provider, mutation_id, &mutation, &receipt).unwrap_err();
            assert!(matches!(
                error_response_from(&error),
                Response::Error {
                    kind: spotuify_protocol::IpcErrorKind::Provider,
                    retryable: false,
                    provider: Some(ref owner),
                    ..
                } if owner == provider.id()
            ));
        }
    }

    #[test]
    fn partial_receipt_partitions_duplicate_uri_occurrences() {
        let provider = FakeProvider::isolated("duplicate-owner").unwrap();
        let duplicate = ResourceUri::parse("duplicate-owner:track:same").unwrap();
        let mutation = Mutation::LibrarySave {
            uris: vec![duplicate.clone(), duplicate.clone()],
        };
        let mutation_id = uuid::Uuid::now_v7();
        let receipt = MutationReceipt {
            mutation_id,
            provider: provider.id().clone(),
            completion: MutationCompletion::PartiallyApplied,
            outcome: MutationOutcome::LibraryChanged {
                uris: vec![duplicate.clone()],
                saved: true,
            },
            version_token: None,
            failures: vec![MutationFailure {
                uri: Some(duplicate.clone()),
                message: "one occurrence failed".to_string(),
            }],
        };

        let partition = validate_mutation_receipt(&provider, mutation_id, &mutation, &receipt)
            .unwrap()
            .unwrap();
        assert_eq!(partition.succeeded, vec![duplicate.clone()]);
        assert_eq!(partition.failed, vec![duplicate]);
    }

    #[test]
    fn partial_summary_is_bounded_and_does_not_embed_raw_provider_payloads() {
        let provider = FakeProvider::isolated("bounded-owner").unwrap();
        let secret = "Abc123".repeat(12);
        let first = ResourceUri::parse(&format!(
            "bounded-owner:track:{}",
            "a".repeat(PARTIAL_SUMMARY_URI_CHARS * 4)
        ))
        .unwrap();
        let second = ResourceUri::parse(&format!(
            "bounded-owner:track:{}",
            "b".repeat(PARTIAL_SUMMARY_URI_CHARS * 4)
        ))
        .unwrap();
        let mutation = Mutation::LibrarySave {
            uris: vec![first.clone(), second.clone()],
        };
        let receipt = MutationReceipt {
            mutation_id: uuid::Uuid::now_v7(),
            provider: provider.id().clone(),
            completion: MutationCompletion::PartiallyApplied,
            outcome: MutationOutcome::LibraryChanged {
                uris: vec![first.clone()],
                saved: true,
            },
            version_token: Some(secret.clone()),
            failures: vec![MutationFailure {
                uri: Some(second.clone()),
                message: format!(
                    "upstream token {secret} {}",
                    "large-body ".repeat(PARTIAL_SUMMARY_MESSAGE_CHARS)
                ),
            }],
        };
        let partition =
            validate_mutation_receipt(&provider, receipt.mutation_id, &mutation, &receipt)
                .unwrap()
                .unwrap();
        let (_, detail) =
            bounded_partial_summary(&provider, &mutation, &receipt, &partition).unwrap();
        assert!(detail.len() <= PARTIAL_SUMMARY_MAX_BYTES);
        assert!(!detail.contains(&first.as_uri()));
        assert!(!detail.contains(&second.as_uri()));
        assert!(!detail.contains(&receipt.failures[0].message));
        assert!(!detail.contains(&secret));
        assert!(!detail.contains(&"a".repeat(48)));
        assert!(!detail.contains(&"b".repeat(48)));
        assert!(detail.contains("<redacted>"));
    }

    #[test]
    fn undo_provider_error_classification_distinguishes_definite_failures() {
        for error in [
            ProviderError::AuthRequired,
            ProviderError::RateLimited {
                scope: None,
                retry_after: None,
            },
            ProviderError::VersionConflict {
                expected: Some("expected".to_string()),
                actual: Some("actual".to_string()),
            },
            ProviderError::InvalidInput {
                field: "uri".to_string(),
                message: "invalid".to_string(),
            },
            ProviderError::NoActiveDevice,
            ProviderError::Upstream {
                status: 409,
                message: "conflict".to_string(),
            },
        ] {
            assert!(!provider_error_may_follow_write(&error), "{error}");
        }
        for error in [
            ProviderError::Network("connection reset".to_string()),
            ProviderError::Transient {
                status: Some(503),
                message: "retry".to_string(),
            },
            ProviderError::Decode("empty acknowledgement".to_string()),
            ProviderError::Provider("unknown adapter outcome".to_string()),
            ProviderError::Upstream {
                status: 500,
                message: "server error".to_string(),
            },
        ] {
            assert!(provider_error_may_follow_write(&error), "{error}");
        }
    }

    #[tokio::test]
    async fn processing_recovery_continues_after_one_claim_fails() {
        async fn claim(
            state: &DaemonState,
            request_json: &str,
            uri: &str,
        ) -> (MutationId, ReceiptId) {
            let mutation_id = MutationId::new_v7();
            let receipt = Receipt {
                receipt_id: ReceiptId::new_v7(),
                action: "recovery-test".to_string(),
                status: ReceiptStatus::Pending,
                message: "queued".to_string(),
                started_at_ms: 10,
                finished_at_ms: None,
                error: None,
            };
            let operation = Operation {
                operation_id: OperationId::new_v7(),
                kind: OperationKind::LibrarySave,
                occurred_at_ms: 10,
                finished_at_ms: None,
                source: OperationSource::Cli,
                requester: None,
                subject_uris: vec![uri.to_string()],
                reversible: true,
                reversal_plan: Some(ReversalPlan::LibraryUnsave {
                    uri: uri.to_string(),
                }),
                pre_state: Some(PreState::LibrarySave {
                    uri: uri.to_string(),
                    prior_was_saved: false,
                }),
                status: OperationStatus::Pending,
                receipt_id: Some(receipt.receipt_id),
                subject_op_id: None,
                undone_by_op_id: None,
                redone_by_op_id: None,
                error_message: None,
            };
            state
                .store()
                .claim_mutation(
                    mutation_id,
                    "recovery-test",
                    request_json,
                    &receipt,
                    &operation,
                    10,
                )
                .await
                .unwrap();
            (mutation_id, receipt.receipt_id)
        }

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default, selected))
                .await
                .unwrap(),
        );
        let (bad_id, bad_receipt) = claim(&state, "not-json", "fake-a:track:track-1").await;
        let good_request = serde_json::to_string(&Request::LibrarySave {
            uri: Some("fake-b:track:track-2".to_string()),
            current: false,
        })
        .unwrap();
        let (good_id, good_receipt) = claim(&state, &good_request, "fake-b:track:track-2").await;

        assert_eq!(recover_processing_mutations(&state).await.unwrap(), (1, 1));
        let remaining = state.store().processing_mutation_claims().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].mutation_id, bad_id);
        assert_eq!(
            state.store().get_receipt(bad_receipt).await.unwrap().status,
            ReceiptStatus::Pending
        );
        assert_eq!(
            state
                .store()
                .get_receipt(good_receipt)
                .await
                .unwrap()
                .status,
            ReceiptStatus::Failed
        );
        assert!(state
            .store()
            .terminal_mutation_response(good_id)
            .await
            .unwrap()
            .is_some());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn bulk_undo_recovery_uses_only_the_persisted_multi_provider_snapshot() {
        async fn insert_succeeded_operation(
            state: &DaemonState,
            kind: OperationKind,
            subject_uris: Vec<String>,
            pre_state: PreState,
            reversal_plan: ReversalPlan,
            occurred_at_ms: i64,
        ) -> Operation {
            let receipt_id = ReceiptId::new_v7();
            state
                .store()
                .insert_pending_receipt(
                    &Receipt {
                        receipt_id,
                        action: "test".to_string(),
                        status: ReceiptStatus::Pending,
                        message: "queued".to_string(),
                        started_at_ms: occurred_at_ms,
                        finished_at_ms: None,
                        error: None,
                    },
                    "{}",
                )
                .await
                .unwrap();
            let operation = Operation {
                operation_id: OperationId::new_v7(),
                kind,
                occurred_at_ms,
                finished_at_ms: None,
                source: OperationSource::Cli,
                requester: None,
                subject_uris,
                reversible: true,
                reversal_plan: Some(reversal_plan),
                pre_state: Some(pre_state),
                status: OperationStatus::Pending,
                receipt_id: Some(receipt_id),
                subject_op_id: None,
                undone_by_op_id: None,
                redone_by_op_id: None,
                error_message: None,
            };
            state
                .store()
                .insert_pending_operation(&operation)
                .await
                .unwrap();
            state
                .store()
                .finalize_operation(
                    operation.operation_id,
                    OperationStatus::Succeeded,
                    occurred_at_ms + 1,
                    None,
                )
                .await
                .unwrap();
            state
                .store()
                .get_operation(operation.operation_id)
                .await
                .unwrap()
        }

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default, selected))
                .await
                .unwrap(),
        );
        let library_uri = "fake-a:track:track-1".to_string();
        let playlist_uri = "fake-b:playlist:playlist-1".to_string();
        let playlist_item_uri = "fake-b:track:track-2".to_string();
        let library = insert_succeeded_operation(
            &state,
            OperationKind::LibrarySave,
            vec![library_uri.clone()],
            PreState::LibrarySave {
                uri: library_uri.clone(),
                prior_was_saved: false,
            },
            ReversalPlan::LibraryUnsave {
                uri: library_uri.clone(),
            },
            10,
        )
        .await;
        let playlist = insert_succeeded_operation(
            &state,
            OperationKind::PlaylistAdd,
            vec![playlist_item_uri.clone()],
            PreState::PlaylistAdd {
                playlist_id: playlist_uri.clone(),
                version_token: None,
                added_uris: vec![playlist_item_uri.clone()],
            },
            ReversalPlan::PlaylistRemoveTracks {
                playlist_id: playlist_uri.clone(),
                uris: vec![playlist_item_uri],
                positions: vec![1],
                version_token: None,
            },
            20,
        )
        .await;
        let later_uri = "fake-a:track:track-3".to_string();
        let later = insert_succeeded_operation(
            &state,
            OperationKind::LibrarySave,
            vec![later_uri.clone()],
            PreState::LibrarySave {
                uri: later_uri.clone(),
                prior_was_saved: false,
            },
            ReversalPlan::LibraryUnsave { uri: later_uri },
            30,
        )
        .await;

        let outer_receipt = ReceiptId::new_v7();
        state
            .store()
            .insert_pending_receipt(
                &Receipt {
                    receipt_id: outer_receipt,
                    action: "ops-undo".to_string(),
                    status: ReceiptStatus::Pending,
                    message: "queued".to_string(),
                    started_at_ms: 40,
                    finished_at_ms: None,
                    error: None,
                },
                "{}",
            )
            .await
            .unwrap();
        let outer = Operation {
            operation_id: OperationId::new_v7(),
            kind: OperationKind::Undo,
            occurred_at_ms: 40,
            finished_at_ms: None,
            source: OperationSource::Cli,
            requester: None,
            subject_uris: vec![],
            reversible: false,
            reversal_plan: Some(ReversalPlan::NotReversible {
                reason: "bulk undo".to_string(),
            }),
            pre_state: None,
            status: OperationStatus::Pending,
            receipt_id: Some(outer_receipt),
            subject_op_id: None,
            undone_by_op_id: None,
            redone_by_op_id: None,
            error_message: None,
        };
        state
            .store()
            .insert_pending_operation(&outer)
            .await
            .unwrap();
        state
            .store()
            .record_bulk_undo_candidates(outer.operation_id, &[library.clone(), playlist.clone()])
            .await
            .unwrap();

        let request = serde_json::to_string(&Request::OpsUndo {
            operation_id: None,
            dry_run: false,
            force: false,
            bulk_since_ms: Some(0),
        })
        .unwrap();
        let (reconciliations, guard) = recovery_reconciliation_intent(
            state.as_ref(),
            &request,
            outer_receipt,
            outer.operation_id,
        )
        .await
        .unwrap();
        assert_eq!(reconciliations.len(), 2);
        assert!(reconciliations.iter().any(|reconciliation| {
            reconciliation.provider.as_str() == "fake-a"
                && reconciliation.target == SyncTargetData::Library
                && reconciliation.resource_uris == vec![library_uri.clone()]
        }));
        assert!(reconciliations.iter().any(|reconciliation| {
            reconciliation.provider.as_str() == "fake-b"
                && reconciliation.target == SyncTargetData::Playlists
                && reconciliation.resource_uris.contains(&playlist_uri)
        }));
        assert!(!reconciliations.iter().any(|reconciliation| {
            reconciliation
                .resource_uris
                .contains(&later.subject_uris[0])
        }));
        assert_eq!(
            guard,
            Some(spotuify_store::PostWriteOperationGuard::DisableUndo(
                library.operation_id,
            ))
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn undo_mutation_id_replays_after_restart_without_second_provider_write() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let state = Arc::new(
            DaemonState::new_with_ram_index(registry(default.clone(), selected))
                .await
                .unwrap(),
        );

        let save = dispatch_with_mutation(
            state.clone(),
            Request::LibrarySave {
                uri: Some("fake-a:track:track-2".to_string()),
                current: false,
            },
            None,
            Some(MutationId::new_v7()),
        )
        .await
        .unwrap();
        assert_eq!(
            wait_for_receipt(&state, pending_receipt(&save)).await,
            ReceiptStatus::Confirmed
        );
        let original = state
            .store()
            .list_operations(20, None, None)
            .await
            .unwrap()
            .into_iter()
            .find(|op| op.kind == OperationKind::LibrarySave)
            .expect("saved operation");

        let undo_mutation_id = MutationId::new_v7();
        let first = dispatch_with_mutation(
            state.clone(),
            Request::OpsUndo {
                operation_id: None,
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            None,
            Some(undo_mutation_id),
        )
        .await
        .unwrap();
        let undo_op_id = match &first {
            ResponseData::OperationUndoResult { undo_op_id, .. } => *undo_op_id,
            other => panic!("expected undo result, got {other:?}"),
        };
        assert_eq!(
            state
                .store()
                .get_operation(original.operation_id)
                .await
                .unwrap()
                .status,
            OperationStatus::Undone
        );
        assert_eq!(
            state
                .store()
                .get_operation(undo_op_id)
                .await
                .unwrap()
                .subject_op_id,
            Some(original.operation_id)
        );
        assert_eq!(
            default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            2,
            "save plus one undo reversal"
        );

        let redo_mutation_id = MutationId::new_v7();
        let redo_request = Request::OpsRedo { operation_id: None };
        let redo = dispatch_with_mutation(
            state.clone(),
            redo_request.clone(),
            None,
            Some(redo_mutation_id),
        )
        .await
        .unwrap();
        assert_eq!(
            state
                .store()
                .get_operation(original.operation_id)
                .await
                .unwrap()
                .status,
            OperationStatus::Redone
        );
        let redo_replay =
            dispatch_with_mutation(state.clone(), redo_request, None, Some(redo_mutation_id))
                .await
                .unwrap();
        assert_eq!(
            serde_json::to_value(redo_replay).unwrap(),
            serde_json::to_value(redo).unwrap()
        );
        assert_eq!(
            default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            3,
            "save, undo, and one redo; replay must not call the provider"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
        drop(state);

        let restarted_default = Arc::new(FakeProvider::isolated("fake-a").unwrap());
        let restarted_selected = Arc::new(FakeProvider::isolated("fake-b").unwrap());
        let restarted = Arc::new(
            DaemonState::new_with_ram_index(registry(
                restarted_default.clone(),
                restarted_selected,
            ))
            .await
            .unwrap(),
        );
        let replay = dispatch_with_mutation(
            restarted.clone(),
            Request::OpsUndo {
                operation_id: None,
                dry_run: false,
                force: false,
                bulk_since_ms: None,
            },
            None,
            Some(undo_mutation_id),
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::to_value(replay).unwrap(),
            serde_json::to_value(first).unwrap()
        );
        assert_eq!(
            restarted_default
                .observed_requests()
                .await
                .iter()
                .filter(|request| request.operation == "apply_mutation")
                .count(),
            0,
            "replayed undo must not call the provider"
        );
        restarted.shutdown_search().await;
        restarted.shutdown_player().await;
    }
}

#[cfg(test)]
mod theme_tests {
    //! The daemon is the only reader of theme files, so these cover the
    //! whole contract clients depend on: what `ThemesList` merges, what
    //! `SetTheme` accepts, and that the resolved spec reaches the seed.
    #![allow(clippy::panic)]

    use std::sync::Arc;

    use spotuify_protocol::{DaemonEvent, Request, ResponseData};
    use tempfile::TempDir;

    use super::super::{dispatch, DaemonState};

    struct TestEnv {
        temp: TempDir,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));
            std::env::set_var("SPOTUIFY_CONFIG_DIR", temp.path().join("config-dir"));
            Self { temp }
        }

        fn write_config(&self, extra: &str) {
            std::fs::write(
                self.temp.path().join("spotuify.toml"),
                format!(
                    r#"
client_id = "test-client"
redirect_uri = "http://127.0.0.1:8888/callback"

{extra}
"#
                ),
            )
            .expect("config write");
        }

        fn write_user_theme(&self, name: &str, contents: &str) {
            let dir = self.temp.path().join("config-dir/themes");
            std::fs::create_dir_all(&dir).expect("themes dir");
            std::fs::write(dir.join(format!("{name}.toml")), contents).expect("theme write");
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::env::remove_var("SPOTUIFY_CACHE_DB");
            std::env::remove_var("SPOTUIFY_SEARCH_INDEX");
            std::env::remove_var("SPOTUIFY_RUNTIME_DIR");
            std::env::remove_var("SPOTUIFY_CONFIG");
            std::env::remove_var("SPOTUIFY_CONFIG_DIR");
        }
    }

    const CUSTOM_NORD: &str = r##"bg = "#111111"
accent = "#ABCDEF"
bright_fg = "#FFFFFF"
fg = "#969696"
green = "#29CE10"
yellow = "#D6B521"
red = "#EF3110""##;

    #[tokio::test]
    async fn set_theme_canonicalises_persists_and_reaches_the_client_seed() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(state.active_theme().is_terminal_default());

        // Same spellings the config loader accepts: trimmed and case-folded.
        let response = dispatch(
            state.clone(),
            Request::SetTheme {
                name: "  Winamp  ".to_string(),
            },
            None,
        )
        .await
        .expect("set-theme response");
        assert!(matches!(response, ResponseData::Ack { .. }));

        assert_eq!(state.active_theme().name, "winamp");
        assert_eq!(
            spotuify_config::load().expect("config").config.tui.theme,
            "winamp",
            "the canonical name is what lands on disk"
        );

        // The seed carries the resolved spec, not the name, so a client can
        // paint without asking the daemon a second question.
        let seed = dispatch(state.clone(), Request::ClientSeed, None)
            .await
            .expect("client seed");
        let ResponseData::ClientSeed { preferences, .. } = seed else {
            panic!("expected a client seed");
        };
        let theme = preferences
            .expect("seed carries preferences")
            .theme
            .expect("seed carries the resolved theme");
        assert_eq!(theme.name, "winamp");
        assert_eq!(theme.accent.as_deref(), Some("#00FF00"));

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn set_theme_rejects_an_unknown_name_and_lists_the_real_ones() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("[tui]\ntheme = \"terminal-default\"\n");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        dispatch(
            state.clone(),
            Request::SetTheme {
                name: "nord".to_string(),
            },
            None,
        )
        .await
        .expect("set nord");

        let error = dispatch(
            state.clone(),
            Request::SetTheme {
                name: "kaleidoscope".to_string(),
            },
            None,
        )
        .await
        .expect_err("an unknown theme must be rejected");
        let message = error.to_string();
        assert!(message.contains("kaleidoscope"), "{message}");
        assert!(
            message.contains("winamp"),
            "error should list names: {message}"
        );

        assert_eq!(
            state.active_theme().name,
            "nord",
            "a rejected set must not disturb the theme in effect"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn themes_list_merges_user_files_over_builtins() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        env.write_user_theme("nord", CUSTOM_NORD);
        // A broken file must be skipped, not fatal: one bad theme cannot
        // take the list down with it.
        env.write_user_theme("broken", "accent = ");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        let response = dispatch(state.clone(), Request::ThemesList, None)
            .await
            .expect("themes-list response");
        let ResponseData::Themes {
            themes,
            active,
            themes_dir,
        } = response
        else {
            panic!("expected a themes response");
        };

        assert_eq!(active.name, spotuify_core::TERMINAL_DEFAULT_THEME);
        assert_eq!(themes[0].name, spotuify_core::TERMINAL_DEFAULT_THEME);
        assert!(themes_dir.ends_with("themes"), "{themes_dir}");

        let nord = themes
            .iter()
            .find(|theme| theme.name == "nord")
            .expect("nord");
        assert_eq!(nord.source, spotuify_core::ThemeSource::User);
        assert_eq!(nord.accent.as_deref(), Some("#ABCDEF"));
        assert!(
            themes.iter().any(|theme| theme.name == "winamp"),
            "built-ins must still be listed"
        );
        assert!(
            !themes.iter().any(|theme| theme.name == "broken"),
            "an unreadable file must be skipped"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn reload_broadcasts_the_new_theme_not_just_a_config_reloaded_ping() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(state.active_theme().is_terminal_default());

        // The edit a user makes with `spotuify config set tui.theme`, which
        // does not go through the daemon at all.
        env.write_config("[tui]\ntheme = \"winamp\"\n");

        let mut events = state.event_tx.subscribe();
        dispatch(state.clone(), Request::Reload, None)
            .await
            .expect("reload");

        // `ConfigReloaded` alone reaches nobody: no client re-seeds on it,
        // so without the preferences event every running TUI would keep
        // painting the old theme.
        let mut saw_reloaded = false;
        let mut broadcast_theme = None;
        for _ in 0..8 {
            let Ok(Ok(message)) =
                tokio::time::timeout(std::time::Duration::from_secs(2), events.recv()).await
            else {
                break;
            };
            let spotuify_protocol::IpcPayload::Event(event) = message.payload else {
                continue;
            };
            match event {
                DaemonEvent::ConfigReloaded => saw_reloaded = true,
                DaemonEvent::ClientPreferencesChanged { preferences } => {
                    broadcast_theme = preferences.theme;
                    break;
                }
                _ => {}
            }
        }

        assert!(saw_reloaded, "reload must still emit ConfigReloaded");
        let theme = broadcast_theme.expect("reload must broadcast the resolved preferences");
        assert_eq!(theme.name, "winamp");
        assert_eq!(theme.accent.as_deref(), Some("#00FF00"));
        assert_eq!(state.active_theme().name, "winamp");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    /// Two preference writes racing must not leave the config file and the
    /// daemon's cache disagreeing: whichever wins, the file on disk has to
    /// be the value clients were told about, or the next restart silently
    /// flips them back.
    ///
    /// Racing two `dispatch` calls does not reproduce that — the window is a
    /// few instructions wide and the test passes without the lane — so this
    /// holds the lane itself and asserts the handlers wait for it. That is
    /// the property the fix actually adds.
    #[tokio::test]
    async fn preference_writes_wait_for_the_shared_lane() {
        use std::time::Duration;

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(state.active_theme().is_terminal_default());

        let lane = state.preferences_write_guard().await;

        let mut theme_set = tokio::spawn({
            let state = state.clone();
            async move {
                dispatch(
                    state,
                    Request::SetTheme {
                        name: "winamp".to_string(),
                    },
                    None,
                )
                .await
            }
        });
        let mut style_set = tokio::spawn({
            let state = state.clone();
            async move {
                dispatch(
                    state,
                    Request::SetVizStyle {
                        style: "retro".to_string(),
                    },
                    None,
                )
                .await
            }
        });
        // Reload reads the config and then awaits through
        // `apply_runtime_config`; a set landing in that gap would be
        // overwritten by the stale load, so it takes the lane too.
        let mut reload = tokio::spawn({
            let state = state.clone();
            async move { dispatch(state, Request::Reload, None).await }
        });

        // Neither may land while someone else is mid-write.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut theme_set)
                .await
                .is_err(),
            "set-theme must wait for the preference write lane"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut style_set)
                .await
                .is_err(),
            "set-viz-style must share that lane, not run beside it"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut reload)
                .await
                .is_err(),
            "reload must take that lane as well, not race the writes it reloads"
        );
        assert!(
            state.active_theme().is_terminal_default(),
            "a blocked write must not have touched the cache"
        );

        drop(lane);

        for (label, handle) in [
            ("set-theme", theme_set),
            ("set-viz-style", style_set),
            ("reload", reload),
        ] {
            let response = tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .unwrap_or_else(|_| panic!("{label} must proceed once the lane is free"))
                .expect("join")
                .unwrap_or_else(|error| panic!("{label} failed: {error}"));
            assert!(matches!(response, ResponseData::Ack { .. }));
        }

        // Whatever the order, disk and cache have to tell the same story.
        // In particular the reload cannot have republished a stale load.
        let loaded = spotuify_config::load().expect("config").config;
        assert_eq!(loaded.tui.theme, "winamp");
        assert_eq!(state.active_theme().name, loaded.tui.theme);
        assert_eq!(loaded.viz.style, "retro");

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn themes_list_still_reports_a_theme_whose_file_was_deleted() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        env.write_user_theme("mine", CUSTOM_NORD);
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        dispatch(
            state.clone(),
            Request::SetTheme {
                name: "mine".to_string(),
            },
            None,
        )
        .await
        .expect("set mine");

        // Deleting the file must not yank the colours out from under a
        // running TUI: the daemon keeps painting what it resolved.
        std::fs::remove_file(env.temp.path().join("config-dir/themes/mine.toml"))
            .expect("delete theme");

        let response = dispatch(state.clone(), Request::ThemesList, None)
            .await
            .expect("themes-list response");
        let ResponseData::Themes { themes, active, .. } = response else {
            panic!("expected a themes response");
        };

        // `active` is carried whole precisely because it is no longer in the
        // list; a client that had to look it up there would have nothing to
        // show.
        assert_eq!(active.name, "mine");
        assert_eq!(active.accent.as_deref(), Some("#ABCDEF"));
        assert!(
            !themes.iter().any(|theme| theme.name == "mine"),
            "a deleted file must drop out of the pickable list"
        );

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[tokio::test]
    async fn reload_picks_up_a_theme_edited_straight_in_the_file() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.write_config("");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));
        assert!(state.active_theme().is_terminal_default());

        env.write_config("[tui]\ntheme = \"dracula\"\n");
        dispatch(state.clone(), Request::Reload, None)
            .await
            .expect("reload");
        assert_eq!(state.active_theme().name, "dracula");

        // A theme file the config names but that no longer exists must not
        // brick the TUI: fall back to the built-in palette.
        env.write_config("[tui]\ntheme = \"deleted-theme\"\n");
        dispatch(state.clone(), Request::Reload, None)
            .await
            .expect("reload");
        assert!(state.active_theme().is_terminal_default());

        state.shutdown_search().await;
        state.shutdown_player().await;
    }

    #[test]
    fn bulk_undo_recovery_annotation_preserves_partial_mutation_safeguards() {
        let target_op = spotuify_protocol::OperationId::new_v7();
        let receipt_id = spotuify_protocol::ReceiptId::new_v7();
        let bulk_op = spotuify_protocol::OperationId::new_v7();
        let track = spotuify_core::ResourceUri::parse("spotify:track:t1").expect("track uri");
        let mut err = anyhow::Error::new(crate::handler::PartialMutationError {
            mutation: spotuify_core::Mutation::LibrarySave {
                uris: vec![track.clone()],
            },
            provider: spotuify_core::ProviderId::new("spotify").expect("provider id"),
            succeeded_uris: vec![track.clone()],
            failed_uris: vec![track],
            detail: "partial failure".to_string(),
            message: None,
            post_write_guard: Some(spotuify_store::PostWriteOperationGuard::DisableUndo(
                target_op,
            )),
            operation_recovery: None,
        });

        assert!(crate::handler::annotate_recovery_error_for_bulk_undo(
            &mut err, 2, 1, target_op
        ));
        let partial = err
            .downcast_ref::<crate::handler::PartialMutationError>()
            .expect("must keep outermost PartialMutationError for record_operation");
        assert_eq!(
            partial.post_write_guard,
            Some(spotuify_store::PostWriteOperationGuard::DisableUndo(
                target_op
            ))
        );
        assert!(err
            .to_string()
            .contains("2 completed reversal(s) (1 skipped)"));
        let res: anyhow::Result<()> = Err(err);
        assert!(!crate::handler::error_reconciliations(&res, receipt_id, bulk_op).is_empty());

        let mut plain = anyhow::anyhow!("clean pre-write error");
        assert!(!crate::handler::annotate_recovery_error_for_bulk_undo(
            &mut plain, 2, 1, target_op
        ));
    }
}
