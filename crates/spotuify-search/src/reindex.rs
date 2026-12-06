use anyhow::Result;

use spotuify_protocol::ReindexStats;
use spotuify_store::Store;

use crate::{SearchIndex, SearchServiceHandle};

pub async fn reindex(store: &Store, search: &SearchServiceHandle) -> Result<ReindexStats> {
    search.rebuild(store).await
}

pub(super) fn rebuild(
    index: &mut SearchIndex,
    store: &Store,
    runtime: &tokio::runtime::Handle,
    response: &tokio::sync::oneshot::Sender<Result<ReindexStats>>,
) -> Result<ReindexStats> {
    let staged = stage_documents(index, store, runtime, response);
    let result = staged.and_then(|indexed| {
        index.commit()?;
        let index_documents = index.num_docs();
        anyhow::ensure!(
            index_documents == u64::from(indexed),
            "search reindex count mismatch: indexed {indexed} SQLite rows but Tantivy reports {index_documents} documents"
        );
        Ok(ReindexStats {
            indexed,
            index_documents,
        })
    });
    if result.is_err() {
        index.writer.rollback()?;
    }
    result
}

fn stage_documents(
    index: &mut SearchIndex,
    store: &Store,
    runtime: &tokio::runtime::Handle,
    response: &tokio::sync::oneshot::Sender<Result<ReindexStats>>,
) -> Result<u32> {
    let mut snapshot = runtime.block_on(store.reader().begin())?;
    index.writer.delete_all_documents()?;

    let mut indexed = 0;
    let mut after_uri = String::new();
    loop {
        anyhow::ensure!(!response.is_closed(), "search reindex cancelled");
        let entries = runtime.block_on(Store::list_media_for_reindex(
            &mut snapshot,
            &after_uri,
            500,
        ))?;
        let Some(last) = entries.last() else {
            break;
        };
        after_uri.clone_from(&last.item.uri);
        for entry in &entries {
            index.add_document(entry)?;
        }
        indexed += entries.len() as u32;
    }

    runtime.block_on(snapshot.commit())?;
    Ok(indexed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spotuify_core::{MediaItem, MediaKind, ProviderId};
    use spotuify_protocol::SearchScopeData;

    #[tokio::test]
    async fn reindex_builds_search_documents_from_sqlite_cache() -> Result<()> {
        let store = Store::in_memory().await?;
        store
            .cache_provider_search_results(
                &ProviderId::new("spotify")?,
                "luther vandross",
                SearchScopeData::Track,
                "remote",
                &[track(
                    "spotify:track:1",
                    "Never Too Much",
                    "Luther Vandross",
                )],
            )
            .await?;
        let (search, _worker) = SearchServiceHandle::start(SearchIndex::in_memory()?);

        let stats = reindex(&store, &search).await?;

        assert_eq!(stats.indexed, 1);
        assert_eq!(stats.index_documents, 1);
        let hits = search.search("luther", SearchScopeData::Track, 10).await?;
        assert_eq!(hits[0].uri, "spotify:track:1");
        Ok(())
    }

    #[tokio::test]
    async fn reindex_keeps_search_readable_until_the_replacement_commits() -> Result<()> {
        let store = Store::in_memory().await?;
        let uri = "spotify:track:existing";
        store
            .upsert_media_items(&[track(uri, "Original", "Artist")], "spotify")
            .await?;
        let (search, worker) = SearchServiceHandle::start(SearchIndex::in_memory()?);
        reindex(&store, &search).await?;
        let replacements = (0..1_501)
            .map(|row| {
                let uri =
                    spotuify_core::ResourceUri::spotify(MediaKind::Track, format!("row{row}"))
                        .expect("valid track uri")
                        .to_string();
                track(&uri, "Replacement", "Artist")
            })
            .collect::<Vec<_>>();
        store.upsert_media_items(&replacements, "spotify").await?;
        store
            .upsert_media_items(&[track(uri, "Replacement", "Artist")], "spotify")
            .await?;
        let snapshot_blocker = store.reader().acquire().await?;
        let next_reindex = tokio::spawn({
            let store = store.clone();
            let search = search.clone();
            async move { reindex(&store, &search).await }
        });
        tokio::task::yield_now().await;

        let hits = search
            .search("original", SearchScopeData::Track, 10)
            .await?;
        assert_eq!(hits.len(), 1);
        assert!(search
            .search("replacement", SearchScopeData::Track, 10)
            .await?
            .is_empty());
        drop(snapshot_blocker);

        let stats = next_reindex.await??;
        assert_eq!(stats.indexed, 1_502);
        assert_eq!(stats.index_documents, 1_502);
        assert!(search
            .search("original", SearchScopeData::Track, 10)
            .await?
            .is_empty());
        assert_eq!(
            search
                .search("replacement", SearchScopeData::Track, 10)
                .await?
                .len(),
            10
        );
        search.request_shutdown().await?;
        worker.await?;
        Ok(())
    }

    fn track(uri: &str, name: &str, artist: &str) -> MediaItem {
        MediaItem {
            id: spotuify_core::ResourceUri::parse(uri)
                .ok()
                .map(|resource| resource.bare_id().to_string()),
            uri: uri.to_string(),
            name: name.to_string(),
            subtitle: artist.to_string(),
            context: "Album".to_string(),
            duration_ms: 180_000,
            image_url: None,
            kind: MediaKind::Track,
            source: Some("spotify".into()),
            freshness: None,
            explicit: None,
            is_playable: None,
            ..Default::default()
        }
    }
}
