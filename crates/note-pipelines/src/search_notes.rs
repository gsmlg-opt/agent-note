use crate::{
    finish_transaction,
    list_notes::{parse_labels, scoped_note_ids},
    Context, Located,
};
use note_core::{weighted_rrf_fuse, DirectoryScope, LabelSelector, SearchResult};
use note_storage::TransactionMode;
use std::collections::{HashMap, HashSet};

const RRF_K: f32 = 60.0;
const TITLE_RRF_WEIGHT: f32 = 3.0;
const CONTENT_RRF_WEIGHT: f32 = 1.0;
const RETRIEVAL_OVERFETCH_FACTOR: usize = 32;
const MIN_RETRIEVAL_CANDIDATES: usize = 128;
const MAX_RETRIEVAL_CANDIDATES: usize = 4_096;

pub async fn search_notes(
    ctx: &Context,
    query: &str,
    limit: usize,
) -> anyhow::Result<Vec<SearchResult>> {
    search_notes_filtered(ctx, query, limit, None).await
}

pub async fn search_notes_filtered(
    ctx: &Context,
    query: &str,
    limit: usize,
    label: Option<String>,
) -> anyhow::Result<Vec<SearchResult>> {
    Ok(
        search_notes_scoped(ctx, query, limit, label, DirectoryScope::All)
            .await?
            .into_iter()
            .map(|result| result.note)
            .collect(),
    )
}

pub async fn search_notes_scoped(
    ctx: &Context,
    query: &str,
    limit: usize,
    label: Option<String>,
    scope: DirectoryScope,
) -> anyhow::Result<Vec<Located<SearchResult>>> {
    let selectors = parse_labels(label.as_deref())?;
    // Report an unknown directory even if inference is unavailable. Resolve it again with
    // the allowed note IDs in the retrieval snapshot to handle concurrent directory changes.
    if let DirectoryScope::Directory { id, .. } = &scope {
        let id = crate::validate_directory_id(id)?;
        let session = ctx.storage().session().await?;
        crate::ensure_directory_exists(session.as_ref(), &id).await?;
    }
    if limit == 0 || query.trim().is_empty() {
        return Ok(Vec::new());
    }
    // Legacy global searches with an empty label collection skip inference. Re-resolve the
    // allowed IDs inside the retrieval snapshot when there are candidates.
    if scope == DirectoryScope::All && !selectors.is_empty() {
        let session = ctx.storage().session().await?;
        if session.matching_note_ids(&selectors).await?.is_empty() {
            return Ok(Vec::new());
        }
    }
    retrieve(ctx, query, limit, &selectors, scope).await
}

async fn retrieve(
    ctx: &Context,
    query: &str,
    limit: usize,
    selectors: &[LabelSelector],
    scope: DirectoryScope,
) -> anyhow::Result<Vec<Located<SearchResult>>> {
    let dense = match ctx.embedder() {
        Some(embedder) => Some(embedder.embed_query(query).await?),
        None => None,
    };
    let transaction = ctx.storage().begin(TransactionMode::Snapshot).await?;
    let result = async {
        let allowed_note_ids = match scoped_note_ids(transaction.as_ref(), scope, selectors).await?
        {
            None if !selectors.is_empty() => Some(transaction.matching_note_ids(selectors).await?),
            ids => ids,
        };
        if allowed_note_ids.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }
        let minimum_score = transaction.get_system_config().await?.search.minimum_score;
        let retrieval_limit = limit
            .saturating_mul(RETRIEVAL_OVERFETCH_FACTOR)
            .clamp(MIN_RETRIEVAL_CANDIDATES, MAX_RETRIEVAL_CANDIDATES);
        let retrieval_limit = allowed_note_ids
            .as_ref()
            .map_or(retrieval_limit, |ids| retrieval_limit.min(ids.len()));
        let allowed_slice = allowed_note_ids.as_deref();
        let title_ranking = transaction
            .title_search(query, retrieval_limit, allowed_slice)
            .await?;
        let dense_ranking = match dense {
            Some(dense) => {
                transaction
                    .dense_search(&dense, retrieval_limit, allowed_slice)
                    .await?
            }
            None => Vec::new(),
        };
        let allowed = allowed_note_ids
            .as_ref()
            .map(|ids| ids.iter().map(String::as_str).collect::<HashSet<_>>());
        let ranked = weighted_rrf_fuse(
            &[
                (TITLE_RRF_WEIGHT, title_ranking.as_slice()),
                (CONTENT_RRF_WEIGHT, dense_ranking.as_slice()),
            ],
            RRF_K,
        )
        .into_iter()
        .take_while(|(_, score)| *score >= minimum_score)
        .filter(|(id, _)| allowed.as_ref().is_none_or(|set| set.contains(id.as_str())))
        .collect::<Vec<_>>();

        let ids = ranked.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>();
        let notes = transaction.note_summaries_by_ids(&ids, None, None).await?;
        let mut locations = transaction.note_locations(&ids).await?;
        let mut notes: HashMap<_, _> = notes
            .into_iter()
            .map(|note| (note.id.clone(), note))
            .collect();
        Ok(ranked
            .into_iter()
            .filter_map(|(id, score)| {
                let note = notes.remove(&id)?;
                let location = locations.remove(&id).unwrap_or_default();
                Some(Located {
                    note: SearchResult { note, score },
                    location,
                })
            })
            .take(limit)
            .collect())
    }
    .await;
    finish_transaction(transaction, result).await
}
