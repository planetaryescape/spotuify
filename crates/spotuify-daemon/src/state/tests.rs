#[cfg(test)]
mod queue_pending_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::super::{
        merge_queue_pending_appends, pending_queue_appends_for, PENDING_QUEUE_APPEND_TTL_MS,
    };
    use spotuify_core::{MediaItem, MediaKind, ProviderId, Queue, ResourceUri};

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
            kind: MediaKind::Track,
            ..Default::default()
        }
    }

    fn queue(items: Vec<MediaItem>, as_of_ms: i64) -> Queue {
        Queue {
            currently_playing: None,
            items,
            session_active: true,
            as_of_ms,
        }
    }

    #[test]
    fn pending_queue_append_keeps_duplicate_visible_until_ttl() {
        let existing = track("spotify:track:a", "Existing");
        let queued = track("spotify:track:a", "Queued duplicate");
        let provider = ProviderId::new("spotify").unwrap();
        let live: std::collections::HashSet<String> =
            std::iter::once(existing.uri.clone()).collect();
        let mut pending =
            pending_queue_appends_for(&provider, &live, std::slice::from_ref(&queued), 100);

        let (merged, changed) = merge_queue_pending_appends(
            &provider,
            queue(vec![existing.clone()], 2),
            &mut pending,
            200,
        );
        assert!(changed);
        assert_eq!(
            merged
                .items
                .iter()
                .map(|item| item.uri.as_str())
                .collect::<Vec<_>>(),
            vec!["spotify:track:a", "spotify:track:a"]
        );

        let (confirmed, changed) = merge_queue_pending_appends(
            &provider,
            queue(vec![existing.clone(), queued], 3),
            &mut pending,
            300,
        );
        assert!(!changed);
        assert_eq!(
            confirmed
                .items
                .iter()
                .map(|item| item.uri.as_str())
                .collect::<Vec<_>>(),
            vec!["spotify:track:a", "spotify:track:a"]
        );

        let (late_stale, changed) =
            merge_queue_pending_appends(&provider, queue(vec![existing], 4), &mut pending, 400);
        assert!(changed);
        assert_eq!(
            late_stale
                .items
                .iter()
                .map(|item| item.uri.as_str())
                .collect::<Vec<_>>(),
            vec!["spotify:track:a", "spotify:track:a"]
        );
    }

    #[test]
    fn pending_queue_append_expires_back_to_live_queue() {
        let existing = track("spotify:track:a", "Existing");
        let queued = track("spotify:track:a", "Queued duplicate");
        let provider = ProviderId::new("spotify").unwrap();
        let live: std::collections::HashSet<String> =
            std::iter::once(existing.uri.clone()).collect();
        let mut pending = pending_queue_appends_for(&provider, &live, &[queued], 100);

        let (merged, changed) = merge_queue_pending_appends(
            &provider,
            queue(vec![existing], 2),
            &mut pending,
            101 + PENDING_QUEUE_APPEND_TTL_MS,
        );

        assert!(!changed);
        assert!(pending.is_empty());
        assert_eq!(
            merged
                .items
                .iter()
                .map(|item| item.uri.as_str())
                .collect::<Vec<_>>(),
            vec!["spotify:track:a"]
        );
    }
}

#[cfg(test)]
mod system_config_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::super::build_system_config;

    fn restore_env(key: &str, value: Option<std::ffi::OsString>) {
        if let Some(value) = value {
            std::env::set_var(key, value);
        } else {
            std::env::remove_var(key);
        }
    }

    #[test]
    fn system_config_includes_analytics_hook_command() {
        let _guard = crate::ENV_LOCK.blocking_lock();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let config_path = temp.path().join("spotuify.toml");
        std::fs::write(
            &config_path,
            r#"
client_id = "client"
client_secret = "secret"

[analytics]
hook_command = "echo hook"
hook_timeout_ms = 1234
"#,
        )
        .expect("write config");

        let old_config = std::env::var_os("SPOTUIFY_CONFIG");
        std::env::set_var("SPOTUIFY_CONFIG", &config_path);

        let system = build_system_config();

        restore_env("SPOTUIFY_CONFIG", old_config);

        let hooks = system.hooks.expect("hook config should be enabled");
        assert_eq!(hooks.hook_command, "echo hook");
        assert_eq!(hooks.timeout_ms, 1234);
    }

    #[test]
    fn system_config_uses_player_event_hook_as_legacy_fallback() {
        let _guard = crate::ENV_LOCK.blocking_lock();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let config_path = temp.path().join("spotuify.toml");
        std::fs::write(
            &config_path,
            r#"
client_id = "client"
client_secret = "secret"

[player]
event_hook = "legacy-hook"
"#,
        )
        .expect("write config");

        let old_config = std::env::var_os("SPOTUIFY_CONFIG");
        std::env::set_var("SPOTUIFY_CONFIG", &config_path);

        let system = build_system_config();

        restore_env("SPOTUIFY_CONFIG", old_config);

        let hooks = system.hooks.expect("legacy hook should be enabled");
        assert_eq!(hooks.hook_command, "legacy-hook");
        assert_eq!(hooks.timeout_ms, 5_000);
    }

    #[test]
    fn system_config_prefers_analytics_hook_over_legacy_player_event_hook() {
        let _guard = crate::ENV_LOCK.blocking_lock();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let config_path = temp.path().join("spotuify.toml");
        std::fs::write(
            &config_path,
            r#"
client_id = "client"
client_secret = "secret"

[player]
event_hook = "legacy-hook"

[analytics]
hook_command = "analytics-hook"
"#,
        )
        .expect("write config");

        let old_config = std::env::var_os("SPOTUIFY_CONFIG");
        std::env::set_var("SPOTUIFY_CONFIG", &config_path);

        let system = build_system_config();

        restore_env("SPOTUIFY_CONFIG", old_config);

        let hooks = system.hooks.expect("analytics hook should be enabled");
        assert_eq!(hooks.hook_command, "analytics-hook");
    }

    #[cfg(feature = "system-integrations")]
    #[test]
    fn system_config_includes_notification_preferences() {
        let _guard = crate::ENV_LOCK.blocking_lock();
        let temp = tempfile::TempDir::new().expect("tempdir");
        let config_path = temp.path().join("spotuify.toml");
        std::fs::write(
            &config_path,
            r#"
client_id = "client"
client_secret = "secret"

[notifications]
enabled = true
summary = "{track}"
body = "{artist}"
on_pause = true
on_resume = true
on_error = false
"#,
        )
        .expect("write config");

        let old_config = std::env::var_os("SPOTUIFY_CONFIG");
        std::env::set_var("SPOTUIFY_CONFIG", &config_path);

        let system = build_system_config();

        restore_env("SPOTUIFY_CONFIG", old_config);

        let notifications = system
            .notifications
            .expect("notification config should be present");
        assert!(notifications.enabled);
        assert_eq!(notifications.summary, "{track}");
        assert_eq!(notifications.body, "{artist}");
        assert!(notifications.on_track_change);
        assert!(notifications.on_pause);
        assert!(notifications.on_resume);
        assert!(!notifications.on_skip);
        assert!(!notifications.on_error);
    }
}

#[cfg(test)]
mod search_startup_repair_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::super::{open_search_service, rebuild_startup_search};
    use spotuify_core::{MediaItem, MediaKind, ProviderId};
    use spotuify_protocol::SearchScopeData;
    use spotuify_search::SearchIndex;
    use spotuify_store::Store;

    #[tokio::test]
    async fn startup_repair_repopulates_cached_media_and_records_reason() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("cache.sqlite");
        let index_path = temp.path().join("search-index");
        let store = Store::open(&db_path, &index_path).await.expect("store");
        store
            .cache_provider_search_results(
                &ProviderId::new("spotify").expect("valid provider id"),
                "luther vandross",
                SearchScopeData::Track,
                "spotify",
                &[MediaItem {
                    id: Some("1".to_string()),
                    uri: "spotify:track:1".to_string(),
                    name: "Never Too Much".to_string(),
                    subtitle: "Luther Vandross".to_string(),
                    context: "Album".to_string(),
                    duration_ms: 180_000,
                    kind: MediaKind::Track,
                    source: Some("spotify".into()),
                    ..Default::default()
                }],
            )
            .await
            .expect("cache media");

        drop(
            SearchIndex::open(&index_path)
                .expect("initial search index")
                .index,
        );
        std::fs::write(index_path.join("meta.json"), b"corrupt metadata")
            .expect("corrupt metadata");

        let (search, worker, rebuild) = open_search_service(&store)
            .await
            .expect("startup search repair");
        assert_eq!(search.num_docs().await.unwrap(), 0);
        rebuild_startup_search(&store, &search, rebuild.unwrap()).await;

        let hits = search
            .search("luther", SearchScopeData::Track, 10)
            .await
            .expect("search repaired index");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].uri, "spotify:track:1");
        assert_eq!(search.num_docs().await.expect("document count"), 1);
        let repairs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sync_events
             WHERE domain = 'search_index_repair/startup_repair' AND status = 'ok'",
        )
        .fetch_one(store.reader())
        .await
        .expect("repair event");
        assert_eq!(repairs, 1);

        search.request_shutdown().await.expect("search shutdown");
        tokio::time::timeout(std::time::Duration::from_secs(2), worker)
            .await
            .expect("worker shutdown timeout")
            .expect("worker join");
    }

    #[tokio::test]
    async fn startup_repair_recovers_valid_schema_with_partial_document_count() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("cache.sqlite");
        let index_path = temp.path().join("search-index");
        let store = Store::open(&db_path, &index_path).await.expect("store");
        store
            .cache_provider_search_results(
                &ProviderId::new("spotify").expect("valid provider id"),
                "partial",
                SearchScopeData::Track,
                "spotify",
                &[MediaItem {
                    id: Some("partial".to_string()),
                    uri: "spotify:track:partial".to_string(),
                    name: "Partial Reindex".to_string(),
                    subtitle: "Artist".to_string(),
                    context: "Album".to_string(),
                    duration_ms: 180_000,
                    kind: MediaKind::Track,
                    source: Some("spotify".into()),
                    ..Default::default()
                }],
            )
            .await
            .expect("cache media");

        // Current-schema but empty index: the state left by a crash between
        // schema recreation and SQLite repopulation.
        drop(SearchIndex::open(&index_path).expect("empty index").index);

        let (search, worker, rebuild) = open_search_service(&store).await.expect("count repair");
        assert_eq!(search.num_docs().await.unwrap(), 0);
        rebuild_startup_search(&store, &search, rebuild.unwrap()).await;
        assert_eq!(search.num_docs().await.unwrap(), 1);
        let repairs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sync_events
             WHERE domain = 'search_index_repair/document_count_mismatch' AND status = 'ok'",
        )
        .fetch_one(store.reader())
        .await
        .unwrap();
        assert_eq!(repairs, 1);

        search.request_shutdown().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), worker)
            .await
            .expect("worker shutdown timeout")
            .expect("worker join");
    }
}

#[cfg(test)]
mod receipt_recovery {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use super::super::{
        build_system_config, recover_pending_receipts, DaemonEventEmitter,
        DaemonSchemaCompatReporter, EventLogWriter,
    };
    use std::collections::HashSet;
    use std::sync::Arc;

    use spotuify_core::ProviderId;
    use spotuify_protocol::{
        DaemonEvent, IpcMessage, IpcPayload, MutationId, Operation, OperationId, OperationKind,
        OperationSource, OperationStatus, Receipt, ReceiptId, ReceiptStatus,
    };
    use spotuify_spotify::client::SchemaCompatReporter;
    use spotuify_store::Store;
    use tokio::sync::{broadcast, watch};

    fn schema_reporter_harness() -> (
        DaemonSchemaCompatReporter,
        broadcast::Receiver<IpcMessage>,
        EventLogWriter,
        watch::Sender<bool>,
        tokio::task::JoinHandle<()>,
    ) {
        let (event_tx, event_rx) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (event_log, worker) = EventLogWriter::spawn(shutdown_rx);
        let events = DaemonEventEmitter {
            event_tx,
            event_log: event_log.clone(),
            system_integration: Arc::new(spotuify_system::SystemIntegration::spawn(
                build_system_config(),
            )),
            order: Arc::new(parking_lot::Mutex::new(())),
        };
        (
            DaemonSchemaCompatReporter {
                events,
                seen: Arc::new(parking_lot::Mutex::new(HashSet::new())),
            },
            event_rx,
            event_log,
            shutdown_tx,
            worker,
        )
    }

    fn receipt(action: &str, status: ReceiptStatus) -> Receipt {
        Receipt {
            receipt_id: ReceiptId::new_v7(),
            action: action.to_string(),
            status,
            message: "queued".to_string(),
            started_at_ms: 10,
            finished_at_ms: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn startup_recovery_fails_pending_receipts_and_emits_finalized_events() {
        let store = Store::in_memory().await.expect("in-memory store");
        let pending = receipt("playlist-add", ReceiptStatus::Pending);
        let confirmed = receipt("queue", ReceiptStatus::Pending);
        store
            .insert_pending_receipt(&pending, "{}")
            .await
            .expect("pending receipt insert");
        store
            .insert_pending_receipt(&confirmed, "{}")
            .await
            .expect("confirmed receipt insert");
        store
            .finalize_receipt(
                confirmed.receipt_id,
                ReceiptStatus::Confirmed,
                "ok",
                20,
                None,
            )
            .await
            .expect("confirmed receipt finalize");
        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);

        let recovered = recover_pending_receipts(&store, &tx, 30)
            .await
            .expect("receipt recovery");

        assert_eq!(recovered, 1);
        let got = store
            .get_receipt(pending.receipt_id)
            .await
            .expect("pending receipt should still exist");
        assert_eq!(got.status, ReceiptStatus::Failed);
        assert_eq!(got.finished_at_ms, Some(30));
        assert!(got
            .error
            .as_ref()
            .is_some_and(|err| err.message.contains("daemon stopped")));
        let still_confirmed = store
            .get_receipt(confirmed.receipt_id)
            .await
            .expect("confirmed receipt should still exist");
        assert_eq!(still_confirmed.status, ReceiptStatus::Confirmed);

        let event = rx.recv().await.expect("finalized event");
        assert!(matches!(
            event.payload,
            IpcPayload::Event(DaemonEvent::MutationFinalized {
                receipt_id,
                status: ReceiptStatus::Failed,
                ..
            }) if receipt_id == pending.receipt_id
        ));
    }

    #[tokio::test]
    async fn startup_receipt_recovery_skips_processing_mutation_receipts() {
        let store = Store::in_memory().await.expect("in-memory store");
        let independent = receipt("independent", ReceiptStatus::Pending);
        store
            .insert_pending_receipt(&independent, "{}")
            .await
            .unwrap();
        let processing = receipt("processing", ReceiptStatus::Pending);
        let operation = Operation {
            operation_id: OperationId::new_v7(),
            kind: OperationKind::LibrarySave,
            occurred_at_ms: 10,
            finished_at_ms: None,
            source: OperationSource::Cli,
            requester: None,
            subject_uris: vec!["fake:track:one".to_string()],
            reversible: false,
            reversal_plan: None,
            pre_state: None,
            status: OperationStatus::Pending,
            receipt_id: Some(processing.receipt_id),
            subject_op_id: None,
            undone_by_op_id: None,
            redone_by_op_id: None,
            error_message: None,
        };
        store
            .claim_mutation(
                MutationId::new_v7(),
                "fingerprint",
                "{}",
                &processing,
                &operation,
                10,
            )
            .await
            .unwrap();
        let (tx, _rx) = broadcast::channel::<IpcMessage>(8);

        assert_eq!(recover_pending_receipts(&store, &tx, 30).await.unwrap(), 1);
        assert_eq!(
            store
                .get_receipt(independent.receipt_id)
                .await
                .unwrap()
                .status,
            ReceiptStatus::Failed
        );
        assert_eq!(
            store
                .get_receipt(processing.receipt_id)
                .await
                .unwrap()
                .status,
            ReceiptStatus::Pending
        );
    }

    #[tokio::test]
    async fn scope_reauth_event_fires_when_stored_token_is_missing_required_scope() {
        use spotuify_protocol::AuthErrorKind;
        use spotuify_spotify::auth::StoredToken;

        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);
        // Reproduces the user-reported drift: stored token issued
        // before `user-follow-read` / `user-follow-modify` were added.
        let stale_token = StoredToken {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: 4_000_000_000,
            scope: "user-read-playback-state user-modify-playback-state \
                    user-read-private user-library-read user-library-modify \
                    playlist-read-private playlist-modify-private playlist-modify-public"
                .to_string(),
            token_type: "Bearer".to_string(),
        };

        let emitted = super::super::emit_scope_reauth_event_if_needed(
            Some(&stale_token),
            &tx,
            Some(ProviderId::new("spotify").expect("valid provider id")),
        );

        assert!(
            emitted,
            "missing-scope token should trigger the proactive re-auth banner event"
        );
        let event = rx.recv().await.expect("scope-reauth event");
        assert!(matches!(
            event.payload,
            IpcPayload::Event(DaemonEvent::AuthError {
                kind: AuthErrorKind::ScopeReauthRequired,
                provider: Some(provider),
            }) if provider.as_str() == "spotify"
        ));
    }

    #[tokio::test]
    async fn scope_reauth_event_silent_when_stored_token_already_carries_every_required_scope() {
        use spotuify_spotify::auth::StoredToken;

        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);
        let healthy_token = StoredToken {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: 4_000_000_000,
            scope: "user-read-playback-state user-read-currently-playing \
                    user-read-recently-played user-read-playback-position \
                    user-modify-playback-state \
                    user-read-private playlist-read-private \
                    playlist-read-collaborative playlist-modify-private \
                    playlist-modify-public user-library-read user-library-modify \
                    user-follow-read user-follow-modify ugc-image-upload \
                    streaming app-remote-control"
                .to_string(),
            token_type: "Bearer".to_string(),
        };

        let emitted = super::super::emit_scope_reauth_event_if_needed(
            Some(&healthy_token),
            &tx,
            Some(ProviderId::new("spotify").expect("valid provider id")),
        );

        assert!(!emitted, "fully-scoped token should not trigger a banner");
        assert!(
            rx.try_recv().is_err(),
            "no AuthError event should be broadcast when scopes are healthy"
        );
    }

    #[tokio::test]
    async fn scope_reauth_event_silent_when_no_token_is_stored_yet() {
        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);

        let emitted = super::super::emit_scope_reauth_event_if_needed(
            None,
            &tx,
            Some(ProviderId::new("spotify").expect("valid provider id")),
        );

        assert!(!emitted, "logged-out users should not see a re-auth banner");
        assert!(
            rx.try_recv().is_err(),
            "no event should be broadcast when there is no stored token"
        );
    }

    #[tokio::test]
    async fn auth_migration_advisory_broadcasts_can_login_flag_once_per_run() {
        use std::sync::atomic::AtomicBool;

        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);
        let latch = AtomicBool::new(false);

        // First-party-only with a configured client_id → advisory Some(true).
        let emitted = super::super::emit_auth_migration_event_if_needed(Some(true), &latch, &tx);
        assert!(
            emitted,
            "first-party-only mode should broadcast the advisory"
        );

        let event = rx.recv().await.expect("advisory event");
        assert!(matches!(
            event.payload,
            IpcPayload::Event(DaemonEvent::AuthMigrationRecommended {
                can_login_dev_app: true,
            })
        ));

        // Latched: a second call in the same run must not re-broadcast.
        let again = super::super::emit_auth_migration_event_if_needed(Some(true), &latch, &tx);
        assert!(
            !again,
            "advisory is once-per-run; latch must suppress repeats"
        );
        assert!(
            rx.try_recv().is_err(),
            "no second advisory event should be broadcast"
        );
    }

    #[tokio::test]
    async fn auth_migration_advisory_silent_for_dev_app_and_hybrid_modes() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (tx, mut rx) = broadcast::channel::<IpcMessage>(8);
        let latch = AtomicBool::new(false);

        // `None` is what `auth_migration_advisory()` returns for dev-app,
        // hybrid, and env-forced-dev-app modes — none warrant the banner.
        let emitted = super::super::emit_auth_migration_event_if_needed(None, &latch, &tx);

        assert!(!emitted, "non-first-party-only modes must stay silent");
        assert!(
            !latch.load(Ordering::Acquire),
            "the latch must not be consumed when the advisory does not apply"
        );
        assert!(
            rx.try_recv().is_err(),
            "no advisory event should be broadcast for dev-app/hybrid modes"
        );
    }

    #[tokio::test]
    async fn schema_compat_reporter_broadcasts_and_logs_event() {
        let (reporter, mut rx, event_log, shutdown, worker) = schema_reporter_harness();

        reporter.report_schema_compat("/me/playlists?limit=50", &["items.followers".into()]);

        let event = rx.recv().await.expect("schema compat event");
        assert!(matches!(
            event.payload,
            IpcPayload::Event(DaemonEvent::SchemaCompat {
                ref endpoint,
                ref missing_keys,
            }) if endpoint == "/me/playlists?limit=50"
                && missing_keys == &vec!["items.followers".to_string()]
        ));
        let snapshot = event_log.snapshot().await;
        assert_eq!(snapshot.len(), 1);
        assert!(matches!(
            snapshot[0].kind,
            spotuify_protocol::LoggedKind::SchemaCompat { .. }
        ));
        let _ = shutdown.send(true);
        worker.await.expect("event log worker");
    }

    #[tokio::test]
    async fn schema_compat_reporter_dedupes_same_endpoint_and_keys() {
        let (reporter, mut rx, event_log, shutdown, worker) = schema_reporter_harness();

        reporter.report_schema_compat(
            "/me/tracks?limit=50",
            &[
                "items.track.popularity".into(),
                "items.track.linked_from".into(),
            ],
        );
        reporter.report_schema_compat(
            "/me/tracks?limit=50",
            &[
                "items.track.linked_from".into(),
                "items.track.popularity".into(),
            ],
        );

        let _ = rx.recv().await.expect("first schema compat event");
        assert!(rx.try_recv().is_err());
        assert_eq!(event_log.snapshot().await.len(), 1);
        let _ = shutdown.send(true);
        worker.await.expect("event log worker");
    }
}

#[cfg(test)]
mod auth_revocation_tests {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use std::ffi::OsString;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use spotuify_core::{
        MediaItem, MediaKind, MusicProvider, Playback, ProviderError, ProviderId, ResourceUri,
        UriScheme,
    };
    use spotuify_player::{DeviceId, PlayerError, PlayerEvent};
    use spotuify_protocol::{
        AuthErrorKind, DaemonEvent, IpcMessage, IpcPayload, Request, ResponseData,
    };
    use spotuify_provider_fake::FakeProvider;
    use spotuify_spotify::auth::StoredToken;
    use tempfile::TempDir;
    use tokio::sync::{broadcast, oneshot};

    use crate::provider_registry::{
        ProviderPlayer, ProviderRegistry, ProviderRuntime, TransportRecovery,
    };

    use super::super::{DaemonState, PlayerCommand, ProviderRegistryKey, TransportCmd};

    struct TestEnv {
        _temp: TempDir,
        old_values: Vec<(&'static str, Option<OsString>)>,
    }

    impl TestEnv {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let old_values = vec![
                (
                    "SPOTUIFY_FAKE_SPOTIFY",
                    std::env::var_os("SPOTUIFY_FAKE_SPOTIFY"),
                ),
                ("SPOTUIFY_CACHE_DB", std::env::var_os("SPOTUIFY_CACHE_DB")),
                (
                    "SPOTUIFY_SEARCH_INDEX",
                    std::env::var_os("SPOTUIFY_SEARCH_INDEX"),
                ),
                (
                    "SPOTUIFY_RUNTIME_DIR",
                    std::env::var_os("SPOTUIFY_RUNTIME_DIR"),
                ),
                ("SPOTUIFY_DATA_DIR", std::env::var_os("SPOTUIFY_DATA_DIR")),
                (
                    "SPOTUIFY_CONFIG_DIR",
                    std::env::var_os("SPOTUIFY_CONFIG_DIR"),
                ),
                ("SPOTUIFY_CONFIG", std::env::var_os("SPOTUIFY_CONFIG")),
            ];

            std::env::set_var("SPOTUIFY_FAKE_SPOTIFY", "1");
            std::env::set_var("SPOTUIFY_CACHE_DB", temp.path().join("cache.sqlite3"));
            std::env::set_var("SPOTUIFY_SEARCH_INDEX", temp.path().join("search-index"));
            std::env::set_var("SPOTUIFY_RUNTIME_DIR", temp.path().join("runtime"));
            std::env::set_var("SPOTUIFY_DATA_DIR", temp.path().join("data"));
            std::env::set_var("SPOTUIFY_CONFIG_DIR", temp.path().join("config"));
            std::env::set_var("SPOTUIFY_CONFIG", temp.path().join("spotuify.toml"));

            Self {
                _temp: temp,
                old_values,
            }
        }

        fn use_spotify_auth_config(&self) {
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::fs::write(
                self._temp.path().join("spotuify.toml"),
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
        }

        fn use_fake_default_with_secondary_spotify(&self) {
            std::env::remove_var("SPOTUIFY_FAKE_SPOTIFY");
            std::fs::write(
                self._temp.path().join("spotuify.toml"),
                r#"
[providers]
default = "local"

[providers.local]
type = "fake"

[providers.custom-cloud]
type = "spotify"
client_id = "secondary-client"
redirect_uri = "http://127.0.0.1:8888/callback"
"#,
            )
            .expect("write fake-default secondary-Spotify config");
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

    fn stored_token() -> StoredToken {
        StoredToken {
            access_token: "access".to_string(),
            refresh_token: "refresh".to_string(),
            expires_at: 4_000_000_000,
            scope: "user-read-playback-state".to_string(),
            token_type: "Bearer".to_string(),
        }
    }

    async fn test_state() -> (TestEnv, DaemonState) {
        let env = TestEnv::new();
        let state = DaemonState::new().await.expect("daemon state");
        (env, state)
    }

    async fn test_spotify_auth_state() -> (TestEnv, DaemonState) {
        let env = TestEnv::new();
        env.use_spotify_auth_config();
        let state = DaemonState::new().await.expect("daemon state");
        (env, state)
    }

    async fn shutdown_state(state: DaemonState) {
        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
    }

    async fn recv_auth_error(
        rx: &mut broadcast::Receiver<IpcMessage>,
        expected: AuthErrorKind,
        expected_provider: &ProviderId,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for AuthError");
            let msg = tokio::time::timeout(remaining, rx.recv())
                .await
                .expect("auth event timeout")
                .expect("auth event");
            if matches!(
                msg.payload,
                IpcPayload::Event(DaemonEvent::AuthError {
                    kind,
                    provider: Some(provider),
                }) if kind == expected && provider == *expected_provider
            ) {
                return;
            }
        }
    }

    fn drain_events(rx: &mut broadcast::Receiver<IpcMessage>) {
        while rx.try_recv().is_ok() {}
    }

    async fn recv_provider_policy(
        rx: &mut broadcast::Receiver<IpcMessage>,
    ) -> (ProviderId, String) {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let message = rx.recv().await.expect("provider policy event");
                if let IpcPayload::Event(DaemonEvent::ProviderPolicy { provider, reason }) =
                    message.payload
                {
                    return (provider, reason);
                }
            }
        })
        .await
        .expect("provider policy event timeout")
    }

    #[tokio::test]
    async fn provider_policy_logging_preserves_emit_order_without_delaying_broadcast() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let mut rx = state.event_tx.subscribe();
        drain_events(&mut rx);
        let provider = ProviderId::new("contended-policy").unwrap();

        state.emit_event(DaemonEvent::ProviderPolicy {
            provider: provider.clone(),
            reason: "first restriction".to_string(),
        });
        state.emit_event(DaemonEvent::ProviderPolicy {
            provider: provider.clone(),
            reason: "second restriction".to_string(),
        });
        let message = tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .expect("broadcast must not wait for the event-log writer")
            .expect("provider policy broadcast");
        assert!(matches!(
            message.payload,
            IpcPayload::Event(DaemonEvent::ProviderPolicy { ref reason, .. })
                if reason == "first restriction"
        ));
        let snapshot = state.event_log_snapshot().await;
        let reasons = snapshot
            .iter()
            .filter_map(|event| match &event.kind {
                spotuify_protocol::LoggedKind::ProviderPolicy {
                    provider: logged,
                    reason,
                } if logged == &provider => Some(reason.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasons, vec!["first restriction", "second restriction"]);

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn mark_auth_revoked_clears_cache_slot_and_emits_once() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_spotify_auth_state().await;
        let mut rx = state.event_tx.subscribe();
        drain_events(&mut rx);

        *state.token_cache.lock().await = Some(stored_token());
        state.update_player_token(Some("stale-access".to_string()));

        let provider = ProviderId::new("spotify").expect("valid provider id");
        state
            .mark_auth_revoked(&ProviderError::AuthRevoked, Some(&provider))
            .await;

        assert!(state.auth_revoked());
        assert!(state.token_cache.lock().await.is_none());
        assert!(state.player_token_slot.read().is_none());
        recv_auth_error(&mut rx, AuthErrorKind::InvalidGrant, &provider).await;

        drain_events(&mut rx);
        state
            .mark_auth_revoked(&ProviderError::AuthRevoked, Some(&provider))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let saw_second_auth = std::iter::from_fn(|| rx.try_recv().ok()).any(|msg| {
            matches!(
                msg.payload,
                IpcPayload::Event(DaemonEvent::AuthError {
                    kind: AuthErrorKind::InvalidGrant,
                    ..
                })
            )
        });
        assert!(!saw_second_auth, "AuthError should be one-shot per latch");

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn mark_auth_required_clears_cache_slot_and_emits_once() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_spotify_auth_state().await;
        let mut rx = state.event_tx.subscribe();
        drain_events(&mut rx);

        *state.token_cache.lock().await = Some(stored_token());
        state.update_player_token(Some("stale-access".to_string()));

        let provider = ProviderId::new("spotify").expect("valid provider id");
        state.mark_auth_required(Some(&provider)).await;

        assert!(state.auth_required());
        assert!(state.token_cache.lock().await.is_none());
        assert!(state.player_token_slot.read().is_none());
        recv_auth_error(&mut rx, AuthErrorKind::NotLoggedIn, &provider).await;

        drain_events(&mut rx);
        state.mark_auth_required(Some(&provider)).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let saw_second_auth = std::iter::from_fn(|| rx.try_recv().ok()).any(|msg| {
            matches!(
                msg.payload,
                IpcPayload::Event(DaemonEvent::AuthError {
                    kind: AuthErrorKind::NotLoggedIn,
                    ..
                })
            )
        });
        assert!(
            !saw_second_auth,
            "AuthRequired should be one-shot per latch"
        );

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn runtime_registry_key_replacement_advances_provider_revision() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let mut revision = state.provider_revision_tx.subscribe();
        let provider = Arc::new(FakeProvider::isolated("revision-owner").unwrap());
        let runtime = ProviderRuntime::with_transport(provider.clone()).unwrap();
        let registry = Arc::new(
            ProviderRegistry::new(provider.id().clone(), [runtime]).expect("valid registry"),
        );

        state
            .install_provider_registry(ProviderRegistryKey::Fake, 0, registry.clone())
            .await
            .expect("initial install");
        revision.changed().await.expect("initial owner revision");
        assert_eq!(*revision.borrow(), 1);
        state
            .install_provider_registry(ProviderRegistryKey::Configured, 0, registry)
            .await
            .expect("replacement install");
        revision.changed().await.expect("provider revision change");
        assert_eq!(*revision.borrow(), 2);

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn injected_custom_player_installs_once_and_attributes_events_to_its_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());

        let (first, second) = tokio::join!(state.providers(), state.providers());
        first.expect("first registry install");
        second.expect("concurrent registry install");
        assert!(state.provider_owns_embedded_player(provider.id()));
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");
        state
            .transport(TransportCmd::PlayUri {
                uri: "custom-media:track:track-1".to_string(),
                position_ms: 0,
            })
            .await
            .expect("custom player transport");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let playback = state.snapshot_playback();
                if playback.item.as_ref().map(|item| item.uri.as_str())
                    == Some("custom-media:track:track-1")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("custom player event attribution");
        assert_eq!(
            state.active_transport_provider().as_ref(),
            Some(provider.id())
        );

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    #[tokio::test]
    async fn reconnect_player_resumes_playback_on_the_local_device() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");
        state.playback_clock.seed_from_cache(
            Playback {
                item: Some(MediaItem {
                    uri: "custom-media:track:track-1".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            spotuify_core::now_ms(),
        );

        state
            .reconnect_player("custom-player-device")
            .await
            .expect("reconnect should resume playback");

        assert!(calls.snapshot().iter().any(|call| {
            matches!(
                call,
                RecordedCall::PlayUri { uri, position_ms }
                    if uri.as_uri() == "custom-media:track:track-1"
                        && *position_ms >= 42_000
            )
        }));

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    #[tokio::test]
    async fn reconnect_player_reports_resume_failure() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        backend.prime_play_uri_error(PlayerError::Playback("resume failed".to_string()));
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");
        state.playback_clock.seed_from_cache(
            Playback {
                item: Some(MediaItem {
                    uri: "custom-media:track:track-1".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            spotuify_core::now_ms(),
        );

        let error = state
            .reconnect_player("custom-player-device")
            .await
            .expect_err("resume failure must reach the caller");
        assert!(error.to_string().contains("resume failed"));

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn reconnect_does_not_register_after_shutdown_failure() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        backend.prime_shutdown_error(PlayerError::Playback(
            "native audio teardown blocked".to_string(),
        ));
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");

        let error = state
            .reconnect_player("custom-player-device")
            .await
            .expect_err("shutdown failure must abort reconnect");

        assert!(error.to_string().contains("native audio teardown blocked"));
        assert_eq!(
            calls
                .snapshot()
                .iter()
                .filter(|call| matches!(call, RecordedCall::RegisterDevice(_)))
                .count(),
            1,
            "reconnect must not construct a replacement sink"
        );

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn initial_player_registration_resumes_cached_local_playback() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.expect("install custom player");
        state.playback_clock.seed_from_cache(
            Playback {
                item: Some(MediaItem {
                    uri: "custom-media:track:track-1".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            spotuify_core::now_ms(),
        );
        let mut events = state.event_tx.subscribe();

        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("initial registration should resume cached playback");

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let event = events.recv().await.expect("player event");
                if matches!(
                    event,
                    IpcMessage {
                        payload: IpcPayload::Event(DaemonEvent::PlaybackChanged {
                            ref action,
                            playback: Some(ref playback),
                        }),
                        ..
                    } if action == "started custom-media:track:track-1"
                        && playback.item.as_ref().map(|item| item.uri.as_str())
                            == Some("custom-media:track:track-1")
                        && playback.progress_ms >= 42_000
                ) {
                    break;
                }
            }
        })
        .await
        .expect("cached playback resume event");

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn audio_output_change_emits_one_playback_resume() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");
        state.playback_clock.seed_from_cache(
            Playback {
                item: Some(MediaItem {
                    uri: "custom-media:track:track-1".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            spotuify_core::now_ms(),
        );
        let mut events = state.event_tx.subscribe();

        let response = crate::handler::dispatch(
            state.clone(),
            Request::SetAudioOutput { device: None },
            None,
        )
        .await
        .expect("audio output change should succeed");
        assert!(matches!(
            response,
            ResponseData::Ack { message } if message.contains("playback resumed")
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
        let mut playback_starts = 0;
        while let Ok(Ok(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
            if matches!(
                event,
                IpcMessage {
                    payload: IpcPayload::Event(DaemonEvent::PlaybackChanged { ref action, .. }),
                    ..
                } if action == "started custom-media:track:track-1"
            ) {
                playback_starts += 1;
            }
        }
        assert_eq!(playback_starts, 1);

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    /// A wedged player actor must not hold a request open forever. Every
    /// `transport()` caller has a fallback (Web API, or `applied: false`);
    /// none of them has one for never returning.
    #[tokio::test]
    async fn transport_gives_up_on_a_stalled_player_actor() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("stalled-player").unwrap(),
            UriScheme::new("stalled-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        // `register_device` still answers, so the device comes up and only
        // the transport lane is jammed.
        backend.transport_gate().stall();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install stalled player");
        state
            .ensure_player_ready("stalled-device")
            .await
            .expect("register stalled player");

        let error = state
            .transport(TransportCmd::Shuffle { on: true })
            .await
            .expect_err("a stalled actor must not answer");
        assert!(
            matches!(error, PlayerError::Timeout(after) if after == super::super::TRANSPORT_TIMEOUT),
            "expected a bounded Timeout, got {error:?}"
        );

        // The actor is single-lane, so the next command queues behind the
        // wedge. It has to give up on its own rather than inherit the stall.
        let error = state
            .transport(TransportCmd::PodcastSpeed {
                speed: spotuify_core::PlaybackSpeed::from_f32(1.5),
            })
            .await
            .expect_err("a queued command behind a stalled actor must not answer");
        assert!(
            matches!(error, PlayerError::Timeout(after) if after == super::super::TRANSPORT_TIMEOUT),
            "expected a bounded Timeout, got {error:?}"
        );

        state.request_shutdown();
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    /// A command that timed out must not be applied late.
    ///
    /// The actor is single-lane. While it is wedged, commands queue behind
    /// the wedge; their callers time out, report failure, and fall back to
    /// the Web API. If the actor then drained the queue unconditionally it
    /// would start playback nobody asked for, seconds after the daemon said
    /// it had not.
    #[tokio::test]
    async fn a_transport_command_its_caller_gave_up_on_is_never_executed() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("abandoning-player").unwrap(),
            UriScheme::new("abandoning-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let gate = backend.transport_gate();
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install player");
        state
            .ensure_player_ready("abandoning-device")
            .await
            .expect("register player");

        // Wedge the actor *inside* a command, the way a long reconnect does,
        // so the next one queues rather than being picked up.
        gate.stall();
        let wedger = {
            let state = state.clone();
            tokio::spawn(async move { state.transport(TransportCmd::Shuffle { on: true }).await })
        };
        // Let the wedging command reach the player before queueing behind it.
        while !calls.contains(&spotuify_player::backends::mock::RecordedCall::Shuffle(
            true,
        )) {
            tokio::task::yield_now().await;
        }

        let abandoned = state
            .transport(TransportCmd::Volume { percent: 42 })
            .await
            .expect_err("a command behind a wedged actor must not answer");
        assert!(
            matches!(abandoned, PlayerError::Timeout(_)),
            "expected a bounded Timeout, got {abandoned:?}"
        );

        gate.release();
        let _ = wedger.await.expect("wedging command joins");

        // A fresh command still works — the actor is not poisoned, it just
        // refuses to run work nobody is waiting for.
        state
            .transport(TransportCmd::Volume { percent: 7 })
            .await
            .expect("a fresh command after the wedge clears");

        let seen = calls.snapshot();
        assert!(
            !seen.contains(&spotuify_player::backends::mock::RecordedCall::Volume(42)),
            "the abandoned command must never reach the backend: {seen:?}"
        );
        assert!(
            seen.contains(&spotuify_player::backends::mock::RecordedCall::Volume(7)),
            "the fresh command must reach the backend: {seen:?}"
        );

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    /// `spotuify speed 1.5` used to answer `applied: true` off a bare
    /// transport success while the `spotuify speed` right after it answered
    /// off `embedded_owns_playback()`. Both now read the same flag, so a
    /// backend that took the rate while some other device is playing reports
    /// "not applied" in both directions.
    #[tokio::test]
    async fn podcast_speed_applied_agrees_between_set_and_get() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("speed-player").unwrap(),
            UriScheme::new("speed-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        // The backend takes the rate, but nothing is playing on it — exactly
        // the split that made set and get disagree.
        backend.accept_podcast_speed();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install speed player");
        state
            .ensure_player_ready("speed-device")
            .await
            .expect("register speed player");
        assert!(
            !state.embedded_owns_playback(),
            "fixture must not have the embedded device playing"
        );

        let set = crate::handlers::playback::dispatch(
            state.clone(),
            Request::PlaybackSpeedSet {
                speed: spotuify_core::PlaybackSpeed::from_f32(1.5),
            },
            None,
            None,
        )
        .await
        .expect("speed-set response");
        let get = crate::handlers::playback::dispatch(
            state.clone(),
            Request::PlaybackSpeedGet,
            None,
            None,
        )
        .await
        .expect("speed-get response");

        let (
            ResponseData::PlaybackSpeed {
                applied: set_applied,
                speed: set_speed,
                ..
            },
            ResponseData::PlaybackSpeed {
                applied: get_applied,
                speed: get_speed,
                ..
            },
        ) = (set, get)
        else {
            panic!("speed requests must answer with PlaybackSpeed");
        };
        assert_eq!(set_speed, get_speed, "the rate itself must round-trip");
        assert_eq!(
            set_applied, get_applied,
            "speed-set and speed-get must agree about `applied`"
        );
        assert!(
            !set_applied,
            "the embedded device is not playing, so the rate is not in effect"
        );

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    #[tokio::test]
    async fn device_handoff_pauses_local_clock_without_reconnecting() {
        async fn flush_player_events(
            sender: &tokio::sync::mpsc::UnboundedSender<PlayerEvent>,
            receiver: &mut tokio::sync::broadcast::Receiver<spotuify_protocol::IpcMessage>,
            marker: &str,
        ) {
            // Ready is relayed after all earlier events, including the clock
            // update that follows per-device volume caching.
            sender
                .send(PlayerEvent::Ready {
                    device_id: DeviceId("event-barrier".to_string()),
                    name: marker.to_string(),
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if let Ok(event) = receiver.recv().await {
                        if matches!(event.payload, spotuify_protocol::IpcPayload::Event(
                            DaemonEvent::PlayerReady { name, .. }
                        ) if name == marker)
                        {
                            break;
                        }
                    }
                }
            })
            .await
            .expect("player relay barrier");
        }

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("spotify").unwrap(),
            UriScheme::Spotify,
            spotuify_provider_fake::FakeDataset::SpotifyCompatibility,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let sender = backend.event_sender();
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::EmbeddedPlayer,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.unwrap();
        state.ensure_player_ready("handoff-device").await.unwrap();
        let mut rx = state.event_tx.subscribe();
        sender
            .send(PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:never-too-much").unwrap(),
                position_ms: 1234,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state.snapshot_playback().is_playing || !state.is_we_are_active() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("local playback observed");
        sender
            .send(PlayerEvent::VolumeChanged { percent: 36 })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while *state.own_device_volume.lock() != Some(36) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("local volume is reflected before handoff");
        let local_device = state
            .snapshot_playback()
            .device
            .expect("local volume seeds device");
        let own_id = super::super::derive_device_id_for_name("handoff-device");
        assert_eq!(local_device.id.as_deref(), Some(own_id.as_str()));
        assert_eq!(local_device.volume_percent, Some(36));
        let before_calls = calls.snapshot().len();
        sender.send(PlayerEvent::Deactivated).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(event) = rx.recv().await {
                    if matches!(event.payload, spotuify_protocol::IpcPayload::Event(DaemonEvent::PlaybackChanged { action, .. }) if action == "deactivated") {
                        break;
                    }
                }
            }
        }).await.expect("handoff playback event");
        assert!(!state.is_we_are_active());
        assert!(!state.snapshot_playback().is_playing);
        assert!(!state
            .reconnect_in_flight
            .load(std::sync::atomic::Ordering::Acquire));
        assert_eq!(
            calls.snapshot().len(),
            before_calls,
            "handoff must not call the backend"
        );

        state.playback_clock.apply_command_result(
            &spotuify_core::Playback {
                item: Some(spotuify_core::MediaItem {
                    uri: "spotify:track:remote-track".to_string(),
                    ..Default::default()
                }),
                device: Some(spotuify_core::Device {
                    id: Some("phone".to_string()),
                    name: "Phone".to_string(),
                    kind: "Smartphone".to_string(),
                    is_active: true,
                    is_restricted: false,
                    volume_percent: None,
                    supports_volume: true,
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::now_ms(),
        );
        sender
            .send(PlayerEvent::TrackChanged {
                uri: ResourceUri::parse("spotify:track:late-metadata").unwrap(),
                position_ms: 0,
            })
            .unwrap();
        sender
            .send(PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:late-playing").unwrap(),
                position_ms: 0,
            })
            .unwrap();
        sender
            .send(PlayerEvent::PositionTick {
                position_ms: 88_000,
            })
            .unwrap();
        sender.send(PlayerEvent::PlaybackPaused).unwrap();
        sender
            .send(PlayerEvent::EndOfTrack {
                uri: ResourceUri::parse("spotify:track:late-playing").unwrap(),
            })
            .unwrap();
        sender
            .send(PlayerEvent::VolumeChanged { percent: 37 })
            .unwrap();
        flush_player_events(&sender, &mut rx, "late-volume-complete").await;
        assert_eq!(*state.own_device_volume.lock(), Some(37));

        let snapshot = state.snapshot_playback();
        assert_eq!(
            snapshot.item.as_ref().map(|item| item.uri.as_str()),
            Some("spotify:track:remote-track")
        );
        assert_eq!(
            snapshot
                .device
                .as_ref()
                .and_then(|device| device.id.as_deref()),
            Some("phone")
        );
        assert_eq!(
            snapshot
                .device
                .as_ref()
                .and_then(|device| device.volume_percent),
            None,
            "late local volume must not overwrite the foreign device volume"
        );
        assert!(
            snapshot.is_playing,
            "late local events must not pause foreign playback"
        );
        assert!(
            !state.is_we_are_active(),
            "late local events must not restore recovery intent"
        );
        assert!(matches!(
            &*state._session_tracker.lock_state_for_test().await,
            crate::session_tracker::SessionState::Idle
        ));
        assert_eq!(
            calls.snapshot().len(),
            before_calls,
            "late events must not reconnect or issue playback commands"
        );

        sender.send(PlayerEvent::Activated).unwrap();
        sender
            .send(PlayerEvent::VolumeChanged { percent: 38 })
            .unwrap();
        flush_player_events(&sender, &mut rx, "activated-volume-complete").await;
        assert_eq!(*state.own_device_volume.lock(), Some(38));
        assert!(
            !state.is_we_are_active(),
            "activation alone must not claim playback"
        );
        assert_eq!(
            state
                .snapshot_playback()
                .item
                .as_ref()
                .map(|item| item.uri.as_str()),
            Some("spotify:track:remote-track")
        );
        assert_eq!(
            state
                .snapshot_playback()
                .device
                .and_then(|device| device.volume_percent),
            None,
            "activation alone must not apply local volume to the foreign device"
        );

        sender
            .send(PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:resumed-local").unwrap(),
                position_ms: 1234,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state.is_we_are_active()
                || state
                    .snapshot_playback()
                    .item
                    .as_ref()
                    .map(|item| item.uri.as_str())
                    != Some("spotify:track:resumed-local")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("a new playback start after activation reclaims the local device");
        assert_eq!(*state.own_device_volume.lock(), Some(38));
        assert!(matches!(
            &*state._session_tracker.lock_state_for_test().await,
            crate::session_tracker::SessionState::Playing { uri, .. }
                if uri == "spotify:track:resumed-local"
        ));
        assert!(!state
            .reconnect_in_flight
            .load(std::sync::atomic::Ordering::Acquire));
        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn delayed_reconnect_is_cancelled_after_handoff() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let active = Arc::new(AtomicBool::new(true));
        let in_flight = Arc::new(AtomicBool::new(false));
        let clock = crate::clock::PlaybackClock::new();
        clock.apply_player_event(
            &PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:never-too-much").unwrap(),
                position_ms: 1234,
            },
            1,
        );
        super::super::schedule_player_reconnect(
            tx,
            in_flight.clone(),
            Some(("spotify:track:never-too-much".to_string(), 1234)),
            Duration::from_millis(25),
            "handoff-device".to_string(),
            super::super::AutomaticReconnectGuard::new(
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                active.clone(),
                clock.clone(),
            ),
        );
        active.store(false, Ordering::Release);
        clock.apply_player_event(&PlayerEvent::Deactivated, 2);
        tokio::time::timeout(Duration::from_secs(1), async {
            while in_flight.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reconnect cancelled");
        assert!(
            rx.try_recv().is_err(),
            "cancelled reconnect must not reach the player actor"
        );
    }

    #[tokio::test]
    async fn delayed_reconnect_respects_foreign_snapshot_even_with_stale_active_flag() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let active = Arc::new(AtomicBool::new(true));
        let in_flight = Arc::new(AtomicBool::new(false));
        let clock = crate::clock::PlaybackClock::new();
        clock.apply_player_event(
            &PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:never-too-much").unwrap(),
                position_ms: 1234,
            },
            1,
        );
        super::super::schedule_player_reconnect(
            tx,
            in_flight.clone(),
            Some(("spotify:track:never-too-much".to_string(), 1234)),
            Duration::from_millis(25),
            "handoff-device".to_string(),
            super::super::AutomaticReconnectGuard::new(
                Arc::new(std::sync::atomic::AtomicU64::new(0)),
                active,
                clock.clone(),
            ),
        );
        clock.apply_command_result(
            &spotuify_core::Playback {
                item: Some(spotuify_core::MediaItem {
                    uri: "spotify:track:remote-track".to_string(),
                    ..Default::default()
                }),
                device: Some(spotuify_core::Device {
                    id: Some("phone".to_string()),
                    name: "Phone".to_string(),
                    kind: "Smartphone".to_string(),
                    is_active: true,
                    is_restricted: false,
                    volume_percent: None,
                    supports_volume: true,
                }),
                is_playing: true,
                ..Default::default()
            },
            2,
        );
        tokio::time::timeout(Duration::from_secs(1), async {
            while in_flight.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("foreign-device reconnect cancelled");
        assert!(
            rx.try_recv().is_err(),
            "foreign playback must win over stale local intent"
        );
    }

    #[tokio::test]
    async fn automatic_reconnect_cancelled_when_handoff_arrives_during_registration() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("spotify").unwrap(),
            UriScheme::Spotify,
            spotuify_provider_fake::FakeDataset::SpotifyCompatibility,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let sender = backend.event_sender();
        let calls = backend.call_log();
        let registration = backend.registration_gate();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::EmbeddedPlayer,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.unwrap();
        state.ensure_player_ready("handoff-device").await.unwrap();
        let mut playback_events = state.event_tx.subscribe();
        sender
            .send(PlayerEvent::PlaybackStarted {
                uri: ResourceUri::parse("spotify:track:never-too-much").unwrap(),
                position_ms: 1234,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let message = playback_events.recv().await.unwrap();
                if matches!(message.payload,
                    IpcPayload::Event(DaemonEvent::PlaybackChanged { ref action, .. })
                        if action == "started spotify:track:never-too-much")
                {
                    break;
                }
            }
        })
        .await
        .expect("local playback relayed after session tracking");
        let session_state_guard = state._session_tracker.lock_state_for_test().await;
        let recovery = super::super::AutomaticReconnectGuard::new(
            state.mutation_seq.clone(),
            state.we_are_active.clone(),
            state.playback_clock.clone(),
        );
        let previous_registrations = calls
            .snapshot()
            .iter()
            .filter(|call| {
                matches!(
                    call,
                    spotuify_player::backends::mock::RecordedCall::RegisterDevice(_)
                )
            })
            .count();
        registration.stall();
        let (resp, response) = oneshot::channel();
        state
            .player_tx
            .send(PlayerCommand::Reconnect {
                name: "handoff-device".to_string(),
                resume: Some(("spotify:track:never-too-much".to_string(), 1234)),
                recovery: Some(recovery),
                resp,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls
                .snapshot()
                .iter()
                .filter(|call| {
                    matches!(
                        call,
                        spotuify_player::backends::mock::RecordedCall::RegisterDevice(_)
                    )
                })
                .count()
                == previous_registrations
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reconnect reached registration gate");
        sender.send(PlayerEvent::Deactivated).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.is_we_are_active() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("handoff revoked active ownership while registration waits");
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.snapshot_playback().is_playing {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("handoff updates the clock before the held tracker lock is released");
        registration.release();
        let result = tokio::time::timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(PlayerError::Playback(message))
            if message == super::super::AUTOMATIC_RECONNECT_SUPERSEDED));
        assert!(
            !calls.snapshot().iter().any(|call| matches!(
                call,
                spotuify_player::backends::mock::RecordedCall::PlayUri { .. }
            )),
            "handed-off playback must never be resumed by the actor"
        );
        assert!(!state.is_we_are_active());
        drop(session_state_guard);
        tokio::time::timeout(Duration::from_secs(2), async {
            while state.snapshot_playback().is_playing {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("handoff remains applied after tracker unlock");
        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn automatic_reconnect_superseded_in_actor_queue_never_shuts_down_player() {
        use std::sync::atomic::AtomicU64;
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        state.providers().await.unwrap();
        state.ensure_player_ready("handoff-device").await.unwrap();
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let generation = Arc::new(AtomicU64::new(0));
        let recovery = super::super::AutomaticReconnectGuard::new(
            generation.clone(),
            active,
            state.playback_clock.clone(),
        );
        generation.fetch_add(1, Ordering::AcqRel);
        let (resp, response) = oneshot::channel();
        state
            .player_tx
            .send(PlayerCommand::Reconnect {
                name: "handoff-device".to_string(),
                resume: None,
                recovery: Some(recovery),
                resp,
            })
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), response)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(PlayerError::Playback(message))
            if message == super::super::AUTOMATIC_RECONNECT_SUPERSEDED));
        assert!(
            state.player_is_connected().await,
            "superseded queued recovery must leave the player connected"
        );
        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn prequeued_policy_event_keeps_stream_provider_and_sanitizes_reason() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-policy").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let event_sender = backend.event_sender();
        let alpha_token = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
        event_sender
            .send(PlayerEvent::ProviderPolicy {
                reason: format!("region restricted for {alpha_token} {}", "🎵".repeat(600)),
            })
            .expect("queue policy before player handoff");
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();

        state.providers().await.expect("install custom player");
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;

        assert_eq!(&event_provider, provider.id());
        assert!(!reason.contains(alpha_token));
        assert!(reason.contains("<redacted>"));
        assert_eq!(
            reason.chars().count(),
            spotuify_protocol::PROVIDER_POLICY_REASON_MAX_CHARS
        );
        assert!(reason.ends_with('…'));

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn inactive_player_policy_event_is_not_hidden_by_remote_transport_owner() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("policy-player").unwrap(),
            UriScheme::new("policy-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let remote_owner = Arc::new(FakeProvider::isolated("remote-owner").unwrap());
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let event_sender = backend.event_sender();
        let player_runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let remote_runtime = ProviderRuntime::with_transport(remote_owner.clone()).unwrap();
        let registry =
            ProviderRegistry::new(provider.id().clone(), [player_runtime, remote_runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();

        state.providers().await.expect("install custom player");
        state.set_active_transport_provider(remote_owner.id().clone());
        drain_events(&mut rx);
        event_sender
            .send(PlayerEvent::ProviderPolicy {
                reason: "account tier blocks local playback".to_string(),
            })
            .expect("emit policy from inactive player stream");

        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "account tier blocks local playback");

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn policy_command_error_emits_once_when_backend_also_emits_event() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("policy-error").unwrap());
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let event_sender = backend.event_sender();
        backend.prime_play_uri_error(PlayerError::ProviderPolicy(
            "account tier blocks local playback".to_string(),
        ));
        backend.prime_volume_error(PlayerError::ProviderPolicy(
            "regional policy blocks local playback".to_string(),
        ));
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("policy-device")
            .await
            .expect("register custom player");
        drain_events(&mut rx);

        let error = state
            .transport(TransportCmd::PlayUri {
                uri: format!("{}:track:track-1", provider.uri_scheme()),
                position_ms: 0,
            })
            .await
            .expect_err("policy error must reach caller");
        assert!(matches!(error, PlayerError::ProviderPolicy(_)));
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "account tier blocks local playback");
        drain_events(&mut rx);

        event_sender
            .send(PlayerEvent::ProviderPolicy {
                reason: "regional policy blocks local playback".to_string(),
            })
            .expect("emit paired backend policy event");
        let error = state
            .transport(TransportCmd::Volume { percent: 50 })
            .await
            .expect_err("paired policy error must reach caller");
        assert!(matches!(error, PlayerError::ProviderPolicy(_)));
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "regional policy blocks local playback");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let duplicates = std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|message| {
                matches!(
                    message.payload,
                    IpcPayload::Event(DaemonEvent::ProviderPolicy { .. })
                )
            })
            .count();
        assert_eq!(duplicates, 0, "paired event and error must be deduplicated");

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn stale_duplicate_cannot_replace_newer_active_policy_or_clear_identity() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let provider = ProviderId::new("spotify").unwrap();
        let mut rx = state.event_tx.subscribe();
        drain_events(&mut rx);

        assert!(state
            .player_policy_events
            .emit_for_provider(provider.clone(), "old restriction"));
        assert!(state
            .player_policy_events
            .emit_for_provider(provider.clone(), "new restriction"));
        assert!(!state
            .player_policy_events
            .emit_for_provider(provider.clone(), "old restriction"));
        assert_eq!(
            state.active_provider_policies(),
            vec![spotuify_protocol::ProviderPolicyNotice {
                provider: provider.clone(),
                reason: "new restriction".to_string(),
            }]
        );

        let barrier = state
            .player_policy_events
            .barrier_for_provider(provider.clone());
        assert!(state.player_policy_events.clear_if_unchanged(&barrier));
        let mut cleared = None;
        while let Ok(message) = rx.try_recv() {
            if let IpcPayload::Event(DaemonEvent::ProviderPolicyCleared { provider, reason }) =
                message.payload
            {
                cleared = Some((provider, reason));
            }
        }
        assert_eq!(cleared, Some((provider, "new restriction".to_string())));
        assert!(state.active_provider_policies().is_empty());

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn operation_success_cannot_clear_policy_newer_than_its_start_barrier() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let provider = ProviderId::new("spotify").unwrap();
        let mut rx = state.event_tx.subscribe();
        drain_events(&mut rx);

        assert!(state
            .player_policy_events
            .emit_for_provider(provider.clone(), "restriction A"));
        let operation_start = state
            .player_policy_events
            .barrier_for_provider(provider.clone());
        assert!(state
            .player_policy_events
            .emit_for_provider(provider.clone(), "restriction B"));

        assert!(
            !state
                .player_policy_events
                .clear_if_unchanged(&operation_start),
            "an older successful operation must not clear a newer policy"
        );
        assert_eq!(
            state.active_provider_policies(),
            vec![spotuify_protocol::ProviderPolicyNotice {
                provider: provider.clone(),
                reason: "restriction B".to_string(),
            }]
        );
        assert!(!std::iter::from_fn(|| rx.try_recv().ok()).any(|message| {
            matches!(
                message.payload,
                IpcPayload::Event(DaemonEvent::ProviderPolicyCleared {
                    provider: cleared_provider,
                    reason,
                }) if cleared_provider == provider && reason == "restriction B"
            )
        }));

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn ready_event_alone_does_not_clear_active_provider_policy() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("policy-ready").unwrap());
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let event_sender = backend.event_sender();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("policy-device")
            .await
            .expect("register custom player");
        drain_events(&mut rx);

        event_sender
            .send(PlayerEvent::ProviderPolicy {
                reason: "restriction remains active".to_string(),
            })
            .expect("emit active policy");
        recv_provider_policy(&mut rx).await;
        event_sender
            .send(PlayerEvent::Ready {
                device_id: DeviceId::new("later-ready"),
                name: "Later Ready".to_string(),
            })
            .expect("emit later readiness");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if matches!(
                    rx.recv().await.expect("ready event"),
                    IpcMessage {
                        payload: IpcPayload::Event(DaemonEvent::PlayerReady { ref name, .. }),
                        ..
                    } if name == "Later Ready"
                ) {
                    break;
                }
            }
        })
        .await
        .expect("ready event timeout");

        assert_eq!(
            state.active_provider_policies(),
            vec![spotuify_protocol::ProviderPolicyNotice {
                provider: provider.id().clone(),
                reason: "restriction remains active".to_string(),
            }]
        );

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn policy_errors_from_register_command_emit_with_installed_provider() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("policy-register").unwrap());
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        backend.prime_register_device_error(PlayerError::ProviderPolicy(
            "registration policy denial".to_string(),
        ));
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();

        state.providers().await.expect("install custom player");
        let error = state
            .ensure_player_ready("policy-device")
            .await
            .expect_err("registration policy must reach caller");
        assert!(error.to_string().contains("registration policy denial"));
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "registration policy denial");

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn policy_errors_from_reconnect_resume_and_warm_paths_emit() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("policy-background").unwrap());
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        backend.prime_play_uri_error(PlayerError::ProviderPolicy(
            "resume policy denial".to_string(),
        ));
        backend.prime_preload_uri_error(PlayerError::ProviderPolicy(
            "preload policy denial".to_string(),
        ));
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        let mut rx = state.event_tx.subscribe();
        state.providers().await.expect("install custom player");
        let track_uri = format!("{}:track:track-1", provider.uri_scheme());

        let (resp, response) = oneshot::channel();
        state
            .player_tx
            .send(PlayerCommand::Reconnect {
                name: "policy-device".to_string(),
                resume: Some((track_uri.clone(), 123)),
                recovery: None,
                resp,
            })
            .await
            .expect("dispatch reconnect");
        let error = response
            .await
            .expect("reconnect response")
            .expect_err("resume policy must reach caller");
        assert!(matches!(error, PlayerError::ProviderPolicy(_)));
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "resume policy denial");

        state.set_we_are_active(true);
        state.prewarm_next_audio(&track_uri);
        let (event_provider, reason) = recv_provider_policy(&mut rx).await;
        assert_eq!(&event_provider, provider.id());
        assert_eq!(reason, "preload policy denial");

        shutdown_state(state).await;
        drop(env);
    }

    #[tokio::test]
    async fn audio_prewarm_skips_inactive_or_dead_session_until_recovery() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("prewarm-gate").unwrap());
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install custom player");
        let worker = state
            .start_queue_warm_scheduler()
            .expect("queue warm worker");
        let track_uri = format!("{}:track:next", provider.uri_scheme());
        let preloads = || {
            calls
                .snapshot()
                .into_iter()
                .filter(|call| matches!(call, RecordedCall::PreloadUri(_)))
                .count()
        };
        let metadata_lookups = || async {
            provider
                .observed_requests()
                .await
                .into_iter()
                .filter(|request| request.operation == "media_item")
                .count()
        };

        let drain_warms = || async {
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.player_warm_tx.capacity() < state.player_warm_tx.max_capacity() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("player actor must drain prewarms");
        };
        let register = || async {
            let (resp, response) = oneshot::channel();
            state
                .player_tx
                .send(PlayerCommand::RegisterDevice {
                    name: "prewarm-device".to_string(),
                    resp,
                })
                .await
                .expect("dispatch register");
            response
                .await
                .expect("register response")
                .expect("register device");
        };

        use futures::FutureExt;

        let result = std::panic::AssertUnwindSafe(async {
            assert!(!state.is_we_are_active());
            state.warm_queue_uris(vec![track_uri.clone()]);
            tokio::time::timeout(Duration::from_secs(2), async {
                while metadata_lookups().await == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("metadata warming must run while audio prewarm is gated");

            register().await;
            for _ in 0..3 {
                state.prewarm_next_audio(&track_uri);
            }
            drain_warms().await;
            assert_eq!(
                preloads(),
                0,
                "a live session that is not the active device must not prewarm audio"
            );

            let (resp, response) = oneshot::channel();
            state
                .player_tx
                .send(PlayerCommand::DropSession { resp })
                .await
                .expect("dispatch drop");
            response
                .await
                .expect("drop response")
                .expect("drop session");
            state.set_we_are_active(true);
            for _ in 0..3 {
                state.prewarm_next_audio(&track_uri);
            }
            drain_warms().await;
            assert_eq!(
                preloads(),
                0,
                "repeated polls against a dead session must not reach the backend"
            );

            register().await;
            state.prewarm_next_audio(&track_uri);
            tokio::time::timeout(Duration::from_secs(2), async {
                while preloads() == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("recovered active session must prewarm audio");
            assert_eq!(preloads(), 1);
        })
        .catch_unwind()
        .await;

        state.request_shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(2), worker).await;
        state.shutdown_search().await;
        state.shutdown_player().await;
        drop(env);
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[tokio::test]
    async fn failed_event_stream_install_restores_registry_player_for_retry() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::isolated("rollback-player").unwrap());
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();

        let worker = state
            .player_worker
            .lock()
            .await
            .take()
            .expect("player event worker");
        worker.abort();
        let _ = worker.await;

        for attempt in 1..=2 {
            let error = match state.providers().await {
                Ok(_) => panic!("closed event worker must reject player install"),
                Err(error) => error,
            };
            assert!(
                error.to_string().contains("player event worker stopped"),
                "attempt {attempt} should retry the restored player, got {error:#}"
            );
            assert!(!error
                .to_string()
                .contains("consumed without completing installation"));
        }

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    #[tokio::test]
    async fn registry_replacement_rehomes_removed_active_transport_owner() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let default = Arc::new(FakeProvider::isolated("owner-a").unwrap());
        let removed = Arc::new(FakeProvider::isolated("owner-b").unwrap());
        let initial = Arc::new(
            ProviderRegistry::new(
                default.id().clone(),
                [
                    ProviderRuntime::with_transport(default.clone()).unwrap(),
                    ProviderRuntime::with_transport(removed.clone()).unwrap(),
                ],
            )
            .unwrap(),
        );
        state.set_active_transport_provider(removed.id().clone());
        state
            .install_provider_registry(ProviderRegistryKey::Fake, 0, initial)
            .await
            .unwrap();
        assert_eq!(
            state.active_transport_provider().as_ref(),
            Some(removed.id())
        );

        let replacement = Arc::new(
            ProviderRegistry::new(
                default.id().clone(),
                [ProviderRuntime::with_transport(default.clone()).unwrap()],
            )
            .unwrap(),
        );
        let before = state.current_mutation_seq();
        state
            .install_provider_registry(ProviderRegistryKey::Configured, 0, replacement)
            .await
            .unwrap();

        assert_eq!(
            state.active_transport_provider().as_ref(),
            Some(default.id())
        );
        assert!(state.current_mutation_seq() > before);
        let seq = state.current_mutation_seq();
        assert!(
            <DaemonState as spotuify_sync::SyncContext>::may_apply_transport_update(
                &state,
                default.id(),
                seq,
            )
        );

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn stale_playback_poll_cannot_persist_after_newer_transport_result() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let state = Arc::new(state);
        let provider = FakeProvider::from_env().unwrap().id().clone();
        state.set_active_transport_provider(provider.clone());
        let captured_seq =
            <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state);
        let stale = Playback {
            item: Some(MediaItem {
                uri: "fake:track:old".to_string(),
                name: "Old".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            is_playing: true,
            ..Default::default()
        };
        let current = Playback {
            item: Some(MediaItem {
                uri: "fake:track:new".to_string(),
                name: "New".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            is_playing: false,
            ..Default::default()
        };

        let lane = state.transport_mutation_lock.clone().lock_owned().await;
        let poll_state = state.clone();
        let poll_provider = provider.clone();
        let poll = tokio::spawn(async move {
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &poll_state,
                &poll_provider,
                &stale,
                captured_seq,
                spotuify_core::now_ms(),
                None,
            )
            .await
        });
        tokio::task::yield_now().await;
        state.bump_mutation_seq();
        state
            .store
            .persist_provider_playback(&provider, &current)
            .await
            .unwrap();
        drop(lane);

        assert_eq!(poll.await.unwrap().unwrap(), None);
        let latest = state.store.latest_playback().await.unwrap().unwrap();
        assert_eq!(
            latest.item.as_ref().map(|item| item.uri.as_str()),
            Some("fake:track:new")
        );

        let state = Arc::try_unwrap(state).ok().expect("test owns daemon state");
        shutdown_state(state).await;
    }

    async fn native_transition_waiting_for_poll_commit(change_owner: bool) {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let provider = FakeProvider::from_env().unwrap().id().clone();
        *state.embedded_provider_id.write() = Some(provider.clone());
        state.set_active_transport_provider(provider.clone());
        state.set_we_are_active(false);
        let mut observed_events = state.event_tx.subscribe();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(PlayerEvent::TrackChanged {
            uri: ResourceUri::parse("fake:track:stale").unwrap(),
            position_ms: 0,
        })
        .unwrap();
        tx.send(PlayerEvent::TrackChanged {
            uri: ResourceUri::parse("fake:track:second-stale").unwrap(),
            position_ms: 0,
        })
        .unwrap();
        let ctx = super::super::PlayerEventForwarder {
            event_emitter: state.event_emitter.clone(),
            session_tracker: state._session_tracker.clone(),
            viz_coordinator: state.viz_coordinator.clone(),
            playback_clock: state.playback_clock.clone(),
            store: state.store.clone(),
            player_tx: state.player_tx.clone(),
            own_device_name: state.own_device_name.clone(),
            own_device_volume: state.own_device_volume.clone(),
            reconnect_in_flight: state.reconnect_in_flight.clone(),
            we_are_active: state.we_are_active.clone(),
            player_health: state.player_health.clone(),
            embedded_sink_on_ready: false,
            player_provider_id: provider.clone(),
            embedded_provider_id: state.embedded_provider_id.clone(),
            player_policy_events: state.player_policy_events.clone(),
            active_transport_provider: state.active_transport_provider.clone(),
            provider_revision_tx: state.provider_revision_tx.clone(),
            mutation_seq: state.mutation_seq.clone(),
            transport_mutation_lock: state.transport_mutation_lock.clone(),
        };
        let lane = state.transport_mutation_lock.lock().await;
        let forward = super::super::forward_player_events(
            tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
            ctx,
        );
        tokio::pin!(forward);
        let advanced = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                _ = &mut forward => panic!("event stream is still open"),
                _ = async {
                    loop {
                        let message = observed_events.recv().await.unwrap();
                        if matches!(message.payload,
                            IpcPayload::Event(DaemonEvent::PlaybackChanged { ref action, .. })
                                if action == "track changed fake:track:second-stale") {
                            break;
                        }
                    }
                } => {}
            }
        })
        .await
        .is_ok();

        let current_provider = if change_owner {
            ProviderId::new("foreign").unwrap()
        } else {
            provider.clone()
        };
        if change_owner {
            state.set_active_transport_provider(current_provider.clone());
        }
        let current = Playback {
            item: Some(MediaItem {
                uri: "fake:track:command-current".into(),
                name: "Command current".into(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            is_playing: true,
            ..Default::default()
        };
        let current_uri = current.item.as_ref().unwrap().uri.clone();
        state.bump_mutation_seq();
        state
            .store
            .persist_provider_playback(&current_provider, &current)
            .await
            .unwrap();
        state.playback_clock.seed_from_cache(
            current,
            spotuify_core::PlaybackStateSource::CommandResult,
            spotuify_core::now_ms(),
        );
        drop(lane);
        drop(tx);
        forward.await;
        let clock = state.snapshot_playback();
        let durable = state.store.latest_playback().await.unwrap().unwrap();
        let observed = (clock.item.unwrap().uri, durable.item.unwrap().uri);
        shutdown_state(state).await;
        assert!(
            advanced,
            "native events must keep arriving while cache persistence is blocked"
        );
        assert_eq!(observed, (current_uri.clone(), current_uri));
    }

    #[tokio::test]
    async fn native_transition_waiting_for_poll_commit_rechecks_transport_owner() {
        native_transition_waiting_for_poll_commit(true).await;
    }

    #[tokio::test]
    async fn native_transition_waiting_for_same_provider_command_preserves_newer_result() {
        native_transition_waiting_for_poll_commit(false).await;
    }

    #[tokio::test]
    async fn delayed_playback_poll_cannot_restore_previous_track_after_native_track_change() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("spotify").unwrap(),
            UriScheme::Spotify,
            spotuify_provider_fake::FakeDataset::SpotifyCompatibility,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let sender = backend.event_sender();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::EmbeddedPlayer,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = DaemonState::new_with_providers(registry).await.unwrap();
        state.providers().await.unwrap();
        state
            .ensure_player_ready("stale-poll-device")
            .await
            .unwrap();
        state.set_active_transport_provider(provider.id().clone());
        let mut rx = state.event_tx.subscribe();

        let old_uri = ResourceUri::parse("spotify:track:old").unwrap();
        let new_uri = ResourceUri::parse("spotify:track:new").unwrap();
        sender
            .send(PlayerEvent::PlaybackStarted {
                uri: old_uri.clone(),
                position_ms: 12_000,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(message) = rx.recv().await {
                    if matches!(
                        message.payload,
                        IpcPayload::Event(DaemonEvent::PlaybackChanged { ref action, .. })
                            if action == "started spotify:track:old"
                    ) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("initial native playback event");

        let poll_before_repeat =
            <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state);
        let stale_poll = Playback {
            item: Some(MediaItem {
                uri: "spotify:track:old".to_string(),
                name: "Old track".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            is_playing: true,
            progress_ms: 18_000,
            ..Default::default()
        };

        // A same-URI TrackChanged is still a native transition. It must
        // invalidate a poll captured before the event without looking like a
        // transport command.
        sender
            .send(PlayerEvent::TrackChanged {
                uri: old_uri,
                position_ms: 15_000,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(message) = rx.recv().await {
                    if matches!(
                        message.payload,
                        IpcPayload::Event(DaemonEvent::PlaybackChanged {
                            ref action,
                            playback: Some(ref playback),
                        }) if action == "track changed spotify:track:old"
                            && playback.item.as_ref().map(|item| item.uri.as_str())
                                == Some("spotify:track:old")
                    ) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("same-track native transition relay and clock barrier");
        let after_repeat =
            <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state);
        assert_eq!(after_repeat.mutation_seq, poll_before_repeat.mutation_seq);
        assert_ne!(
            after_repeat.player_transition,
            poll_before_repeat.player_transition
        );
        assert_eq!(
            state.current_mutation_seq(),
            poll_before_repeat.mutation_seq
        );
        assert_eq!(
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &state,
                provider.id(),
                &stale_poll,
                poll_before_repeat,
                spotuify_core::now_ms(),
                None,
            )
            .await
            .unwrap(),
            None,
            "same-URI native transition rejects an earlier captured poll"
        );

        // This models the Web API response captured while the previous track
        // was current, before the native player advances without a transport
        // command or provider-owner change.
        let captured_seq = after_repeat;
        sender
            .send(PlayerEvent::TrackChanged {
                uri: new_uri,
                position_ms: 0,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(message) = rx.recv().await {
                    if matches!(
                        message.payload,
                        IpcPayload::Event(DaemonEvent::PlaybackChanged {
                            ref action,
                            playback: Some(ref playback),
                        }) if action == "track changed spotify:track:new"
                            && playback.item.as_ref().map(|item| item.uri.as_str())
                                == Some("spotify:track:new")
                    ) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("native track-change relay and clock barrier");
        assert_eq!(
            state.current_mutation_seq(),
            captured_seq.mutation_seq,
            "a native track change with the same transport owner is not a command mutation"
        );
        assert_ne!(
            <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state),
            captured_seq,
            "a different-track native transition invalidates an earlier poll revision"
        );

        let sampled_at_ms = spotuify_core::now_ms();
        let _persisted =
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &state,
                provider.id(),
                &stale_poll,
                captured_seq,
                sampled_at_ms,
                None,
            )
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let cached = state.store.latest_playback().await.unwrap();
                if cached
                    .as_ref()
                    .and_then(|p| p.item.as_ref())
                    .is_some_and(|item| item.uri == "spotify:track:new")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("native playback cache catches up without blocking the event relay");
        let clock = state.snapshot_playback();
        let durable = state.store.latest_playback().await.unwrap().unwrap();
        let stale_poll_state = (
            clock.item.as_ref().map(|item| item.uri.clone()),
            durable.item.as_ref().map(|item| item.uri.clone()),
        );

        // A response captured after the transition can still be stale. Spotify
        // can name the embedded device while returning its previous track;
        // the provider state-change timestamp lets the daemon identify it.
        let transition_at_ms = clock.sampled_at_ms.expect("native sample timestamp");
        let own_device_id = state.own_device_id().expect("embedded device id");
        let stale_own_device_poll = Playback {
            item: Some(MediaItem {
                uri: "spotify:track:old".to_string(),
                name: "Old track".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            device: Some(spotuify_core::Device {
                id: Some(own_device_id.clone()),
                name: "stale-poll-device".to_string(),
                kind: "Speaker".to_string(),
                is_active: true,
                is_restricted: false,
                volume_percent: None,
                supports_volume: true,
            }),
            is_playing: true,
            progress_ms: 20_000,
            provider_timestamp_ms: Some(transition_at_ms.saturating_sub(1)),
            ..Default::default()
        };
        let after_transition =
            <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state);
        assert_eq!(
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &state,
                provider.id(),
                &stale_own_device_poll,
                after_transition,
                spotuify_core::now_ms(),
                stale_own_device_poll.provider_timestamp_ms,
            )
            .await
            .unwrap(),
            None,
            "a poll captured after the event is rejected when its own-device state timestamp predates the transition"
        );

        // A genuinely current poll from another device still has to rebase
        // track and device state through the same production seams, even when
        // its state timestamp predates the local transition.
        let current_remote = Playback {
            item: Some(MediaItem {
                uri: "spotify:track:remote-current".to_string(),
                name: "Current remote track".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            device: Some(spotuify_core::Device {
                id: Some("phone".to_string()),
                name: "Phone".to_string(),
                kind: "Smartphone".to_string(),
                is_active: true,
                is_restricted: false,
                volume_percent: None,
                supports_volume: true,
            }),
            is_playing: true,
            progress_ms: 2_000,
            provider_timestamp_ms: Some(transition_at_ms.saturating_sub(1)),
            ..Default::default()
        };
        let remote_sampled_at_ms = spotuify_core::now_ms();
        let _remote_persisted =
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &state,
                provider.id(),
                &current_remote,
                <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state),
                remote_sampled_at_ms,
                current_remote.provider_timestamp_ms,
            )
            .await
            .unwrap();
        let reconciled_remote = state.snapshot_playback();

        let current_own_device = Playback {
            item: Some(MediaItem {
                uri: "spotify:track:own-current".to_string(),
                name: "Current embedded track".to_string(),
                kind: MediaKind::Track,
                ..Default::default()
            }),
            device: Some(spotuify_core::Device {
                id: Some(state.own_device_id().expect("embedded device id")),
                name: "stale-poll-device".to_string(),
                kind: "Speaker".to_string(),
                is_active: true,
                is_restricted: false,
                volume_percent: None,
                supports_volume: true,
            }),
            is_playing: true,
            progress_ms: 3_000,
            provider_timestamp_ms: Some(transition_at_ms.saturating_add(1)),
            ..Default::default()
        };
        state.set_we_are_active(true);
        let own_sampled_at_ms = spotuify_core::now_ms();
        let own_persisted =
            <DaemonState as spotuify_sync::SyncContext>::commit_playback_poll_if_current(
                &state,
                provider.id(),
                &current_own_device,
                <DaemonState as spotuify_sync::SyncContext>::observe_playback_poll_revision(&state),
                own_sampled_at_ms,
                current_own_device.provider_timestamp_ms,
            )
            .await
            .unwrap();
        let reconciled_own = state.snapshot_playback();

        shutdown_state(state).await;
        drop(env);

        assert_eq!(
            reconciled_remote
                .item
                .as_ref()
                .map(|item| item.uri.as_str()),
            Some("spotify:track:remote-current"),
            "a current remote track poll must still reconcile"
        );
        assert_eq!(
            reconciled_remote
                .device
                .as_ref()
                .and_then(|device| device.id.as_deref()),
            Some("phone"),
            "a current remote device poll must still reconcile"
        );
        assert!(
            own_persisted.is_some(),
            "a newer own-device poll is current"
        );
        assert_eq!(
            reconciled_own.item.as_ref().map(|item| item.uri.as_str()),
            Some("spotify:track:own-current"),
            "a newer own-device poll must still reconcile"
        );
        assert_eq!(
            reconciled_own
                .device
                .as_ref()
                .and_then(|device| device.id.as_deref()),
            Some(own_device_id.as_str()),
            "a newer own-device poll must preserve the embedded device"
        );
        assert_eq!(
            stale_poll_state,
            (
                Some("spotify:track:new".to_string()),
                Some("spotify:track:new".to_string()),
            ),
            "a delayed old-track poll must not replace the native track in the clock or durable cache"
        );
    }

    #[tokio::test]
    async fn reload_auth_clears_cache_and_keeps_missing_credentials_gated() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_spotify_auth_state().await;

        *state.token_cache.lock().await = Some(stored_token());
        state.update_player_token(Some("stale-access".to_string()));
        state
            .auth_revoked
            .store(true, std::sync::atomic::Ordering::Release);
        state
            .auth_required
            .store(true, std::sync::atomic::Ordering::Release);

        state.reload_auth(None).await.expect("reload auth");

        assert!(!state.auth_revoked());
        assert!(state.auth_required());
        assert!(state.token_cache.lock().await.is_none());
        assert!(state.player_token_slot.read().is_none());

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn reload_auth_targets_secondary_spotify_behind_no_auth_default() {
        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        env.use_fake_default_with_secondary_spotify();
        spotuify_spotify::auth::save_dev_app_token_for("custom-cloud", &stored_token())
            .expect("seed secondary Spotify credential");
        let state = Arc::new(DaemonState::new().await.expect("daemon state"));

        *state.token_cache.lock().await = Some(stored_token());
        state.auth_revoked.store(true, Ordering::Release);
        state.auth_required.store(true, Ordering::Release);

        let response = crate::handlers::admin::dispatch(state.clone(), Request::ReloadAuth, None)
            .await
            .expect("reload secondary Spotify auth");

        assert!(matches!(response, ResponseData::Ack { .. }));
        assert!(!state.auth_revoked());
        assert!(!state.auth_required());
        assert!(
            state.token_cache.lock().await.is_none(),
            "reload must clear the secondary Spotify token cache"
        );
        let target = state
            .configured_health_auth_target()
            .await
            .expect("configured health auth target");
        assert_eq!(target.provider_id.as_str(), "custom-cloud");

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
    }

    #[cfg(feature = "embedded-playback")]
    #[tokio::test]
    async fn provider_registry_remains_discoverable_while_auth_revoked() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_spotify_auth_state().await;
        state.auth_revoked.store(true, Ordering::Release);

        let registry = state
            .providers()
            .await
            .expect("provider catalog remains usable");
        assert_eq!(registry.default_id().as_str(), "spotify");
        assert!(state.auth_revoked());

        shutdown_state(state).await;
    }

    #[cfg(feature = "embedded-playback")]
    #[tokio::test]
    async fn provider_registry_remains_discoverable_while_auth_required() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_spotify_auth_state().await;
        state.auth_required.store(true, Ordering::Release);

        let registry = state
            .providers()
            .await
            .expect("provider catalog remains usable");
        assert_eq!(registry.default_id().as_str(), "spotify");
        assert!(state.auth_required());

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn timeout_borrows_receiver_so_late_ack_survives() {
        // Regression guard for `transport_fast`: it used to pass the
        // receiver *by value* into `tokio::time::timeout`, so on the
        // deadline the receiver was dropped and the player actor's late
        // ack (success or failure) vanished after we had already told
        // clients the command applied. Borrowing the receiver keeps it
        // open; the `Dispatched { ack }` variant then hands it to the
        // reconcile watcher. This locks the exact channel contract.
        use tokio::sync::oneshot;
        let (tx, mut rx) = oneshot::channel::<spotuify_player::PlayerResult<()>>();

        // First poll: the actor hasn't acked yet, so the deadline elapses
        // without consuming the receiver.
        let timed_out = tokio::time::timeout(Duration::from_millis(5), &mut rx)
            .await
            .is_err();
        assert!(timed_out, "deadline should elapse before the ack");

        // The actor replies late with a failure; the still-open receiver
        // delivers it instead of dropping it on the floor.
        tx.send(Err(spotuify_player::PlayerError::Playback(
            "spirc rejected".to_string(),
        )))
        .expect("receiver must still be open");
        let late = rx.await.expect("ack channel should stay open");
        assert!(late.is_err(), "late failure must be observable: {late:?}");
    }

    #[test]
    fn auto_reconnect_decision_covers_eligibility_inflight_and_giveup() {
        use super::super::{should_auto_reconnect_player, PLAYER_RECONNECT_GIVE_UP_AFTER};

        assert!(should_auto_reconnect_player(false, true, false, 0));
        assert!(!should_auto_reconnect_player(true, true, false, 0));
        assert!(!should_auto_reconnect_player(false, false, false, 0));
        assert!(!should_auto_reconnect_player(false, true, true, 0));
        assert!(!should_auto_reconnect_player(
            false,
            true,
            false,
            PLAYER_RECONNECT_GIVE_UP_AFTER
        ));
    }

    async fn disconnected_player_for_health_probe(
        error: Option<PlayerError>,
    ) -> (Arc<DaemonState>, spotuify_player::backends::mock::CallLog) {
        let provider = Arc::new(FakeProvider::new());
        let (mut backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        if let Some(error) = error {
            backend.prime_register_device_error(error);
        }
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::EmbeddedPlayer,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.unwrap();
        state.set_active_transport_provider(provider.id().clone());
        assert!(state.embedded_owns_global_transport());
        assert!(!state.player_is_connected().await);
        (state, calls)
    }

    async fn wait_for_health_reconnect(state: &DaemonState) {
        tokio::time::timeout(Duration::from_secs(8), async {
            while state.reconnect_in_flight.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("health reconnect finished");
    }

    #[tokio::test]
    async fn idle_health_reconnect_registers_without_resuming_foreign_playback() {
        use spotuify_core::Device;
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let (state, calls) = disconnected_player_for_health_probe(None).await;
        let foreign = spotuify_core::Playback {
            item: Some(MediaItem {
                uri: "fake:track:track-1".to_string(),
                ..Default::default()
            }),
            is_playing: true,
            device: Some(Device {
                id: Some("phone".to_string()),
                name: "Phone".to_string(),
                is_active: true,
                kind: "Smartphone".to_string(),
                is_restricted: false,
                volume_percent: None,
                supports_volume: true,
            }),
            ..Default::default()
        };
        state
            .playback_clock
            .apply_command_result(&foreign, spotuify_core::now_ms());
        state.set_we_are_active(false);
        let health = state.probe_player_health(1000).await;
        assert_eq!(health.reconnect_attempts, 1);
        assert_eq!(health.current_backoff_ms, 5000);
        wait_for_health_reconnect(&state).await;

        assert!(state.player_is_connected().await);
        let observed = calls.snapshot();
        assert!(observed
            .iter()
            .any(|call| matches!(call, RecordedCall::RegisterDevice(_))));
        assert!(!observed.iter().any(|call| matches!(
            call,
            RecordedCall::PlayUri { .. } | RecordedCall::PlayContext(_)
        )));
        assert_eq!(state.snapshot_playback().device, foreign.device);
        assert!(state.snapshot_playback().is_playing);
        assert!(!state.is_we_are_active());
        shutdown_state(Arc::try_unwrap(state).ok().unwrap()).await;
    }

    #[tokio::test]
    async fn idle_health_reconnect_stops_on_auth_error_or_failure_ceiling() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        for (error, prior_failures) in [
            (PlayerError::Auth("credentials rejected".to_string()), 0),
            (
                PlayerError::Network("connection refused".to_string()),
                super::super::PLAYER_RECONNECT_GIVE_UP_AFTER - 1,
            ),
        ] {
            let (state, calls) = disconnected_player_for_health_probe(Some(error)).await;
            state.auth_required.store(true, Ordering::Release);
            assert_eq!(state.probe_player_health(1000).await.reconnect_attempts, 0);
            state.auth_required.store(false, Ordering::Release);
            state.player_health.lock().consecutive_failures = prior_failures;
            super::super::schedule_player_reconnect(
                state.player_tx.clone(),
                state.reconnect_in_flight.clone(),
                None,
                Duration::ZERO,
                state.configured_device_name(),
                super::super::AutomaticReconnectGuard::new(
                    state.mutation_seq.clone(),
                    state.we_are_active.clone(),
                    state.playback_clock.clone(),
                )
                .for_health_probe(&state, true),
            );
            wait_for_health_reconnect(&state).await;

            let health = state.probe_player_health(2000).await;
            assert!(health.gave_up);
            assert_eq!(health.consecutive_failures, prior_failures + 1);
            assert_eq!(health.reconnect_attempts, 0);
            assert_eq!(
                calls
                    .snapshot()
                    .iter()
                    .filter(|call| matches!(call, RecordedCall::RegisterDevice(_)))
                    .count(),
                1
            );
            shutdown_state(Arc::try_unwrap(state).ok().unwrap()).await;
        }
    }

    #[tokio::test]
    async fn reconnect_player_marks_health_connected_before_next_probe() {
        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let (state, _calls) = disconnected_player_for_health_probe(None).await;
        assert!(!state.player_health_snapshot().connected);

        state
            .reconnect_player("spotuify-test")
            .await
            .expect("reconnect succeeds");

        let health = state.player_health_snapshot();
        assert!(health.connected);
        assert_eq!(health.consecutive_failures, 0);
        assert!(!health.gave_up);
        shutdown_state(Arc::try_unwrap(state).ok().unwrap()).await;
    }

    #[tokio::test]
    async fn reroute_audio_output_aborts_when_inactive_or_superseded() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let _env = TestEnv::new();
        let (state, calls) = disconnected_player_for_health_probe(None).await;
        state.set_we_are_active(false);
        let seq_before = state.mutation_seq.load(Ordering::Acquire);

        let result = state
            .reroute_audio_output("spotuify-test")
            .await
            .expect("inactive reroute succeeds as no-op");
        assert!(result.is_none());
        assert_eq!(state.mutation_seq.load(Ordering::Acquire), seq_before);
        assert!(calls.snapshot().is_empty());

        state.set_we_are_active(true);
        let reroute_state = state.clone();
        let handle =
            tokio::spawn(async move { reroute_state.reroute_audio_output("spotuify-test").await });
        state.set_we_are_active(false);
        state.bump_mutation_seq();
        let superseded = handle
            .await
            .expect("join reroute task")
            .expect("superseded reroute returns Ok(None)");
        assert!(superseded.is_none());
        assert!(!calls
            .snapshot()
            .iter()
            .any(|call| matches!(call, RecordedCall::PlayUri { .. })));
        shutdown_state(Arc::try_unwrap(state).ok().unwrap()).await;
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_capped() {
        use super::super::{reconnect_backoff, PLAYER_RECONNECT_MAX_BACKOFF};
        use std::time::Duration;

        // First drop (0/1 failures) keeps the historical 1s.
        assert_eq!(reconnect_backoff(0), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(1), Duration::from_secs(1));
        // Then doubles: 2→2s, 3→4s, 4→8s, 5→16s.
        assert_eq!(reconnect_backoff(2), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(4));
        assert_eq!(reconnect_backoff(4), Duration::from_secs(8));
        assert_eq!(reconnect_backoff(5), Duration::from_secs(16));
        // Caps at the ceiling and never overflows/panics for huge inputs.
        assert_eq!(reconnect_backoff(6), PLAYER_RECONNECT_MAX_BACKOFF);
        assert_eq!(reconnect_backoff(100), PLAYER_RECONNECT_MAX_BACKOFF);
        assert_eq!(reconnect_backoff(u32::MAX), PLAYER_RECONNECT_MAX_BACKOFF);
        // Monotone non-decreasing.
        let mut prev = Duration::ZERO;
        for n in 0..40u32 {
            let b = reconnect_backoff(n);
            assert!(b >= prev, "backoff decreased at n={n}");
            prev = b;
        }
    }

    #[test]
    fn classify_audio_flow_covers_all_verdicts() {
        use super::super::{classify_audio_flow, AudioFlowVerdict};
        let thr = 6_000;

        // Not playing → inert regardless of counter.
        assert_eq!(
            classify_audio_flow(false, Some(100), Some(100), 99_999, thr),
            AudioFlowVerdict::NotPlaying
        );
        // No counter (non-embedded backend) → inert.
        assert_eq!(
            classify_audio_flow(true, None, None, 0, thr),
            AudioFlowVerdict::NotPlaying
        );
        // First observation while playing → assume flowing.
        assert_eq!(
            classify_audio_flow(true, Some(0), None, 0, thr),
            AudioFlowVerdict::Flowing
        );
        // Counter advanced → flowing.
        assert_eq!(
            classify_audio_flow(true, Some(200), Some(100), 4_000, thr),
            AudioFlowVerdict::Flowing
        );
        // Counter DECREASED (sink reset on a fresh start) → flowing, NOT stalled.
        assert_eq!(
            classify_audio_flow(true, Some(5), Some(900_000), 9_999, thr),
            AudioFlowVerdict::Flowing
        );
        // Flat while playing, within grace → buffering (tolerate).
        assert_eq!(
            classify_audio_flow(true, Some(100), Some(100), 4_000, thr),
            AudioFlowVerdict::Buffering
        );
        // Flat while playing, past grace → stalled.
        assert_eq!(
            classify_audio_flow(true, Some(100), Some(100), 6_000, thr),
            AudioFlowVerdict::Stalled
        );
    }

    #[test]
    fn resume_target_only_when_playing_on_our_device() {
        use super::super::resume_target_after_drop;
        use spotuify_core::{Device, MediaItem, Playback};

        let own = "ourdevice";
        let device = |id: &str| Device {
            id: Some(id.to_string()),
            name: "d".to_string(),
            kind: "Speaker".to_string(),
            is_active: true,
            is_restricted: false,
            volume_percent: None,
            supports_volume: true,
        };
        let item = MediaItem {
            uri: "spotify:track:abc".to_string(),
            ..Default::default()
        };
        let playing_on = |dev: Option<Device>| Playback {
            item: Some(item.clone()),
            device: dev,
            is_playing: true,
            progress_ms: 42_000,
            ..Default::default()
        };

        let own_name = "spotuify-hume";

        // Playing on our device → resume at the dropped position.
        assert_eq!(
            resume_target_after_drop(&playing_on(Some(device(own))), Some(own), Some(own_name)),
            Some(("spotify:track:abc".to_string(), 42_000))
        );
        // Silent drop with no recorded device → assume ours, resume.
        assert_eq!(
            resume_target_after_drop(&playing_on(None), Some(own), Some(own_name)),
            Some(("spotify:track:abc".to_string(), 42_000))
        );
        // Handed off to a different active device → do NOT steal playback back.
        assert_eq!(
            resume_target_after_drop(
                &playing_on(Some(device("phone"))),
                Some(own),
                Some(own_name)
            ),
            None
        );
        // Handed off to a device that reports NO id (car head units do this) —
        // it is still a foreign device, matched by name. Regression for
        // 2026-06-29: id-less car playback classified as "assume ours" made
        // stall recovery steal the car's session.
        let car = Device {
            id: None,
            name: "My Car".to_string(),
            kind: "CarThing".to_string(),
            is_active: true,
            is_restricted: true,
            volume_percent: None,
            supports_volume: false,
        };
        assert_eq!(
            resume_target_after_drop(&playing_on(Some(car)), Some(own), Some(own_name)),
            None
        );
        // An id-less device whose name IS ours (id lost in a lossy payload) →
        // still ours, resume.
        let own_by_name = Device {
            id: None,
            name: own_name.to_string(),
            kind: "Speaker".to_string(),
            is_active: true,
            is_restricted: false,
            volume_percent: None,
            supports_volume: true,
        };
        assert_eq!(
            resume_target_after_drop(&playing_on(Some(own_by_name)), Some(own), Some(own_name)),
            Some(("spotify:track:abc".to_string(), 42_000))
        );
        // Paused at drop time → nothing to resume (matches the chosen policy).
        let mut paused = playing_on(Some(device(own)));
        paused.is_playing = false;
        assert_eq!(
            resume_target_after_drop(&paused, Some(own), Some(own_name)),
            None
        );
        // Playing but no known track URI → nothing actionable.
        let mut no_uri = playing_on(Some(device(own)));
        no_uri.item = None;
        assert_eq!(
            resume_target_after_drop(&no_uri, Some(own), Some(own_name)),
            None
        );
    }

    #[tokio::test]
    async fn reactivation_and_manual_reset_clear_reconnect_give_up() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        // Simulate the health loop having latched into "gave up" after repeated
        // failed probes.
        {
            let mut health = state.player_health.lock();
            health.gave_up = true;
            health.consecutive_failures = super::super::PLAYER_RECONNECT_GIVE_UP_AFTER + 1;
        }

        // Re-activating this device (false -> true transition) must forgive the
        // give-up so the backstop resumes.
        state.set_we_are_active(true);
        {
            let health = state.player_health.lock();
            assert!(!health.gave_up, "re-activation must clear gave_up");
            assert_eq!(
                health.consecutive_failures, 0,
                "re-activation must zero the failure count"
            );
        }

        // `reset_give_up` reports whether anything was latched: true once, then
        // false (idempotent).
        {
            let mut health = state.player_health.lock();
            health.gave_up = true;
        }
        assert!(state.reset_give_up(), "first reset clears the latch");
        assert!(!state.reset_give_up(), "second reset is a no-op");

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn audio_stall_recovery_fires_only_when_device_is_wanted() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        state.providers().await.expect("install fake player");

        // Not active and nothing to resume → the watchdog must not reconnect.
        state.set_we_are_active(false);
        assert!(
            !state.trigger_audio_stall_recovery(1_000),
            "stall recovery must not fire when the device is not wanted"
        );

        // Active → schedule a reconnect and record the attempt. `schedule_player_
        // reconnect` flips `reconnect_in_flight` synchronously (swap before the
        // spawn), so the recovery is observable immediately.
        state.set_we_are_active(true);
        let before = state.player_health_snapshot().reconnect_attempts;
        assert!(
            state.trigger_audio_stall_recovery(2_000),
            "stall recovery must fire when the device is active"
        );
        let after = state.player_health_snapshot().reconnect_attempts;
        assert_eq!(after, before + 1, "a reconnect attempt must be recorded");

        // A reconnect is now in flight → a duplicate stall must be suppressed.
        assert!(
            !state.trigger_audio_stall_recovery(2_500),
            "a reconnect already in flight must suppress a duplicate recovery"
        );

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn audio_stall_recovery_resumes_the_interrupted_track() {
        use spotuify_player::backends::mock::RecordedCall;

        let _guard = crate::ENV_LOCK.lock().await;
        let env = TestEnv::new();
        let provider = Arc::new(FakeProvider::with_identity(
            ProviderId::new("custom-player").unwrap(),
            UriScheme::new("custom-media").unwrap(),
            spotuify_provider_fake::FakeDataset::Standard,
        ));
        let (backend, events) =
            spotuify_player::backends::mock::MockPlayerBackend::new_for_provider(
                provider.id().clone(),
                provider.uri_scheme().clone(),
            );
        let calls = backend.call_log();
        let runtime = ProviderRuntime::with_player(
            provider.clone(),
            None,
            ProviderPlayer::new(Box::new(backend), events),
            TransportRecovery::RemoteOnly,
        )
        .unwrap();
        let registry = ProviderRegistry::new(provider.id().clone(), [runtime]).unwrap();
        let state = Arc::new(DaemonState::new_with_providers(registry).await.unwrap());
        state.providers().await.expect("install custom player");
        state
            .ensure_player_ready("custom-player-device")
            .await
            .expect("custom player ready");
        state.set_active_transport_provider(provider.id().clone());
        state.playback_clock.seed_from_cache(
            Playback {
                item: Some(MediaItem {
                    uri: "custom-media:track:track-1".to_string(),
                    kind: MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                progress_ms: 42_000,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            1_000,
        );
        state.set_we_are_active(true);

        assert!(state.handle_audio_stall(2_000));
        assert!(!state.snapshot_playback().is_playing);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if calls.snapshot().iter().any(|call| {
                    matches!(
                        call,
                        RecordedCall::PlayUri { uri, position_ms }
                            if uri.as_uri() == "custom-media:track:track-1"
                                && *position_ms >= 42_000
                    )
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stall recovery should resume the interrupted track");

        state.request_shutdown();
        state.shutdown_player().await;
        state.shutdown_search().await;
        state
            .shutdown_background_tasks(Duration::from_millis(100))
            .await;
        drop(env);
    }

    #[tokio::test]
    async fn secondary_transport_never_reconnects_default_player_with_foreign_playback() {
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        let state = Arc::new(state);
        state.providers().await.expect("install fake player");
        state.set_active_transport_provider(
            ProviderId::new("secondary-remote").expect("valid provider id"),
        );
        state.playback_clock.seed_from_cache(
            spotuify_core::Playback {
                item: Some(MediaItem {
                    uri: "secondary:track:foreign".to_string(),
                    kind: spotuify_core::MediaKind::Track,
                    ..Default::default()
                }),
                is_playing: true,
                device: None,
                ..Default::default()
            },
            spotuify_core::PlaybackStateSource::Cache,
            1_000,
        );
        state.set_we_are_active(true);
        let before = state.player_health_snapshot().reconnect_attempts;

        assert!(!state.embedded_owns_global_transport());
        assert!(!state.trigger_audio_stall_recovery(2_000));
        state.probe_player_health(2_000).await;
        assert_eq!(
            state.player_health_snapshot().reconnect_attempts,
            before,
            "secondary playback must not schedule the default provider player"
        );

        shutdown_state(Arc::try_unwrap(state).ok().unwrap()).await;
    }

    #[tokio::test]
    async fn idless_foreign_device_clears_we_are_active_and_reads_foreign() {
        // Regression for 2026-06-29: car head units report `device.id: null`
        // in /me/player. The old id-only match early-returned, leaving
        // `we_are_active` stale-true, and the audio-flow watchdog then stole
        // the car's playback onto this machine.
        use spotuify_core::{Device, Playback};

        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        *state.own_device_name.lock() = Some("spotuify-hume".to_string());

        let car = Device {
            id: None,
            name: "My Car".to_string(),
            kind: "CarThing".to_string(),
            is_active: true,
            is_restricted: true,
            volume_percent: None,
            supports_volume: false,
        };
        let playing_in_car = Playback {
            device: Some(car),
            is_playing: true,
            ..Default::default()
        };

        state.set_we_are_active(true);
        state.note_active_device(&playing_in_car);
        assert!(
            !state.is_we_are_active(),
            "an id-less foreign device must clear we_are_active"
        );
        assert!(
            state.active_device_is_foreign(&playing_in_car),
            "an id-less foreign device must read as foreign for the watchdog"
        );

        // Our own device matched by name (id-less payload) → ours, not foreign.
        let own_by_name = Device {
            id: None,
            name: "spotuify-hume".to_string(),
            kind: "Speaker".to_string(),
            is_active: true,
            is_restricted: false,
            volume_percent: None,
            supports_volume: true,
        };
        let playing_here = Playback {
            device: Some(own_by_name),
            is_playing: true,
            ..Default::default()
        };
        state.note_active_device(&playing_here);
        assert!(
            state.is_we_are_active(),
            "our own device matched by name must set we_are_active"
        );
        assert!(!state.active_device_is_foreign(&playing_here));

        // Unknown device (None) is not provably foreign and leaves the flag.
        let unknown = Playback {
            is_playing: true,
            ..Default::default()
        };
        state.note_active_device(&unknown);
        assert!(state.is_we_are_active(), "None device must leave the flag");
        assert!(!state.active_device_is_foreign(&unknown));

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn own_device_always_present_in_merged_device_list() {
        // Regression for 2026-07-06: after a session drop with another
        // device active, the daemon deliberately idles the player — but
        // `connected_own_device` returning None made spotuify-hume vanish
        // from every client's device list, so nothing could transfer
        // playback back without a manual `spotuify reconnect`. (The test
        // binary builds without `embedded-playback`, which otherwise
        // seeds this name at construction, so set it explicitly.)
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        *state.own_device_name.lock() = Some("spotuify-hume".to_string());
        assert!(
            !state.player_is_connected().await,
            "precondition: embedded player is not connected in this test"
        );

        let entry = state
            .own_device_entry()
            .await
            .expect("own device entry must exist even while the player is idle");
        assert_eq!(entry.name, "spotuify-hume");
        assert!(
            !entry.is_active,
            "an idle own device is listed but inactive"
        );

        let provider = state.providers().await.unwrap().default_id().clone();
        let devices = crate::handler::cached_devices_with_own_device(&state, &provider)
            .await
            .expect("device list");
        assert!(
            devices.iter().any(|d| d.id == entry.id),
            "own device must appear in the merged device list"
        );
        // The transfer handler's reconnect-on-demand gate must recognise
        // the synthesized entry as ours.
        assert!(
            state.device_is_ours(&entry),
            "synthesized own-device entry must match device_is_ours"
        );

        shutdown_state(state).await;
    }

    #[tokio::test]
    async fn fake_backend_keeps_audio_watchdog_inert() {
        // The fake/mock backend exposes no audio counter, so `audio_samples()`
        // is None and `classify_audio_flow` returns NotPlaying every tick — the
        // watchdog stays inert and smoke.sh can never trigger a spurious
        // stall-reconnect. This guard documents that invariant: if a future
        // change gives the mock a live counter, re-check the false-stall risk
        // (a flat counter while the clock reads playing would fire recovery).
        let _guard = crate::ENV_LOCK.lock().await;
        let (_env, state) = test_state().await;
        assert_eq!(
            state.audio_samples(),
            None,
            "fake backend must expose no audio counter"
        );
        assert!(
            state.status().audio_health.is_none(),
            "no counter → no audio_health surfaced"
        );
        shutdown_state(state).await;
    }
}

#[cfg(test)]
mod phase_9_1_translate {
    #![allow(clippy::panic, clippy::unwrap_used)]

    //! Phase 9.1 — PlayerEvent → DaemonEvent translation. Pure
    //! function, no daemon spin-up needed. Adversarial: assert each
    //! lifecycle event maps to exactly one DaemonEvent with all
    //! fields preserved, and every playback-progress event maps to
    //! None so the wire bus stays clean during 9.1 (Phase 9.3 wires
    //! a richer position event).

    use super::super::translate_player_event;
    use spotuify_core::{ProviderId, ResourceUri};
    use spotuify_player::{DeviceId, PlayerEvent};
    use spotuify_protocol::DaemonEvent;

    fn provider() -> ProviderId {
        ProviderId::new("nebula").expect("valid provider id")
    }

    fn translate(event: PlayerEvent) -> Option<DaemonEvent> {
        translate_player_event(event, &provider())
    }

    fn player_ready(event: DaemonEvent) -> Option<(String, String)> {
        match event {
            DaemonEvent::PlayerReady { device_id, name } => Some((device_id, name)),
            _ => None,
        }
    }

    fn player_failed(event: DaemonEvent) -> Option<(String, u32)> {
        match event {
            DaemonEvent::PlayerFailed { reason, restarts } => Some((reason, restarts)),
            _ => None,
        }
    }

    #[test]
    fn ready_translates_with_device_id_and_name() {
        let translated = translate(PlayerEvent::Ready {
            device_id: DeviceId::new("dev-7"),
            name: "studio".to_string(),
        })
        .expect("Ready must translate");
        let (device_id, name) = player_ready(translated).expect("expected PlayerReady");
        assert_eq!(device_id, "dev-7");
        assert_eq!(name, "studio");
    }

    #[test]
    fn degraded_translates_with_reason() {
        let translated = translate(PlayerEvent::Degraded {
            reason: "spirc-timeout".to_string(),
        })
        .expect("Degraded must translate");
        assert!(
            matches!(translated, DaemonEvent::PlayerDegraded { ref reason } if reason == "spirc-timeout"),
            "got {translated:?}"
        );
    }

    #[test]
    fn provider_policy_translates_with_installed_provider_and_redacted_reason() {
        let raw_token = "OWZhZWQzM2QtNjI1NC00MzEwLWFhZGMTNzEzZjBjMjM2U2VjcmV0MTIz";
        let translated = translate(PlayerEvent::ProviderPolicy {
            reason: format!("region restricted for {raw_token}"),
        })
        .expect("ProviderPolicy must translate");
        assert!(matches!(
            translated,
            DaemonEvent::ProviderPolicy { provider, reason }
                if provider.as_str() == "nebula"
                    && reason.contains("<redacted>")
                    && !reason.contains(raw_token)
        ));
    }

    #[test]
    fn session_disconnected_translates_with_reason() {
        let translated = translate(PlayerEvent::SessionDisconnected {
            reason: "session-invalid".to_string(),
        })
        .expect("SessionDisconnected must translate");
        assert!(
            matches!(translated, DaemonEvent::SessionDisconnected { ref reason } if reason == "session-invalid"),
            "got {translated:?}"
        );
    }

    #[test]
    fn activation_boundary_does_not_emit_a_playback_event() {
        assert!(translate(PlayerEvent::Activated).is_none());
    }

    #[test]
    fn failed_translates_with_restart_count() {
        let translated = translate(PlayerEvent::Failed {
            reason: "sink-panic-budget".to_string(),
            restarts: 5,
        })
        .expect("Failed must translate");
        let (reason, restarts) = player_failed(translated).expect("expected PlayerFailed");
        assert_eq!(reason, "sink-panic-budget");
        assert_eq!(restarts, 5);
    }

    #[test]
    fn playback_events_translate_to_playback_changed() {
        let cases = [
            (
                PlayerEvent::PlaybackStarted {
                    uri: ResourceUri::parse("spotify:track:abc").unwrap(),
                    position_ms: 0,
                },
                "started spotify:track:abc",
            ),
            (PlayerEvent::PlaybackPaused, "paused"),
            (PlayerEvent::PlaybackResumed, "resumed"),
            (
                PlayerEvent::TrackChanged {
                    uri: ResourceUri::parse("spotify:track:def").unwrap(),
                    position_ms: 0,
                },
                "track changed spotify:track:def",
            ),
            (
                PlayerEvent::EndOfTrack {
                    uri: ResourceUri::parse("spotify:track:ghi").unwrap(),
                },
                "ended spotify:track:ghi",
            ),
        ];

        for (event, expected) in cases {
            let translated = translate(event).expect("playback event should emit");
            assert!(
                matches!(translated, DaemonEvent::PlaybackChanged { ref action, .. } if action == expected),
                "got {translated:?}"
            );
        }
    }

    #[test]
    fn high_frequency_playback_events_stay_local() {
        for event in [
            PlayerEvent::PositionTick {
                position_ms: 12_000,
            },
            PlayerEvent::PreloadNext {
                uri: ResourceUri::parse("spotify:track:abc").unwrap(),
            },
        ] {
            assert!(
                translate(event.clone()).is_none(),
                "{event:?} should not produce a broadcast event"
            );
        }
    }
}
