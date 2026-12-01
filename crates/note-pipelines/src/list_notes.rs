use crate::context::Context;
use note_core::{try_parse_label_selectors, Note, NoteListItem};

pub const DEFAULT_LIST_LIMIT: i64 = 10;
pub const MAX_LIST_LIMIT: i64 = 1_000;

pub fn normalized_list_limit(limit: Option<i64>) -> i64 {
    limit.unwrap_or(DEFAULT_LIST_LIMIT).clamp(0, MAX_LIST_LIMIT)
}

pub fn normalized_list_offset(offset: Option<i64>) -> i64 {
    offset.unwrap_or(0).max(0)
}

#[derive(Debug, Default, Clone)]
pub struct ListNotesParams {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub label: Option<String>,
}

pub async fn list_notes(ctx: &Context, params: ListNotesParams) -> anyhow::Result<Vec<Note>> {
    let session = ctx.storage().session().await?;
    let selectors = params
        .label
        .as_deref()
        .map(try_parse_label_selectors)
        .transpose()
        .map_err(anyhow::Error::new)?
        .unwrap_or_default();
    let mut notes = session
        .list_notes(&selectors, params.limit, params.offset)
        .await?;
    drop(session);
    for note in &mut notes {
        crate::hydrate_note_attachments(ctx, note).await?;
    }
    Ok(notes)
}

pub async fn list_all_notes(ctx: &Context) -> anyhow::Result<Vec<Note>> {
    let session = ctx.storage().session().await?;
    let mut notes = session.list_all_notes().await?;
    drop(session);
    for note in &mut notes {
        crate::hydrate_note_attachments(ctx, note).await?;
    }
    Ok(notes)
}

pub async fn list_note_summaries(
    ctx: &Context,
    params: ListNotesParams,
) -> anyhow::Result<Vec<NoteListItem>> {
    let session = ctx.storage().session().await?;
    let selectors = params
        .label
        .as_deref()
        .map(try_parse_label_selectors)
        .transpose()
        .map_err(anyhow::Error::new)?
        .unwrap_or_default();
    Ok(session
        .list_note_summaries(&selectors, params.limit, params.offset)
        .await?)
}

pub async fn count_notes(ctx: &Context, label: Option<String>) -> anyhow::Result<usize> {
    let session = ctx.storage().session().await?;
    let selectors = label
        .as_deref()
        .map(try_parse_label_selectors)
        .transpose()
        .map_err(anyhow::Error::new)?
        .unwrap_or_default();
    Ok(session.count_notes(&selectors).await?)
}

pub async fn list_deleted_note_summaries(ctx: &Context) -> anyhow::Result<Vec<NoteListItem>> {
    let session = ctx.storage().session().await?;
    Ok(session.list_deleted_note_summaries().await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_pagination_normalizes_defaults_bounds_and_offsets() {
        assert_eq!(normalized_list_limit(None), 10);
        assert_eq!(normalized_list_limit(Some(0)), 0);
        assert_eq!(normalized_list_limit(Some(25)), 25);
        assert_eq!(normalized_list_limit(Some(-1)), 0);
        assert_eq!(normalized_list_limit(Some(2_000)), 1_000);

        assert_eq!(normalized_list_offset(None), 0);
        assert_eq!(normalized_list_offset(Some(-1)), 0);
        assert_eq!(normalized_list_offset(Some(25)), 25);
    }
}

pub async fn list_located_note_summaries(
    ctx: &Context,
    params: ListNotesParams,
    scope: note_core::DirectoryScope,
) -> anyhow::Result<Vec<crate::Located<NoteListItem>>> {
    let selectors = parse_labels(params.label.as_deref())?;
    let transaction = ctx
        .storage()
        .begin(note_storage::TransactionMode::Snapshot)
        .await?;
    let result = async {
        let notes = match scoped_note_ids(transaction.as_ref(), scope, &selectors).await? {
            Some(ids) => {
                transaction
                    .note_summaries_by_ids(
                        &ids,
                        Some(normalized_list_limit(params.limit)),
                        Some(normalized_list_offset(params.offset)),
                    )
                    .await?
            }
            None => {
                transaction
                    .list_note_summaries(&selectors, params.limit, params.offset)
                    .await?
            }
        };
        crate::directories::locate_summaries(transaction.as_ref(), notes).await
    }
    .await;
    crate::finish_transaction(transaction, result).await
}

pub async fn count_notes_scoped(
    ctx: &Context,
    label: Option<String>,
    scope: note_core::DirectoryScope,
) -> anyhow::Result<usize> {
    let selectors = parse_labels(label.as_deref())?;
    let transaction = ctx
        .storage()
        .begin(note_storage::TransactionMode::Snapshot)
        .await?;
    let result = async {
        match scoped_note_ids(transaction.as_ref(), scope, &selectors).await? {
            Some(ids) => Ok(ids.len()),
            None => Ok(transaction.count_notes(&selectors).await?),
        }
    }
    .await;
    crate::finish_transaction(transaction, result).await
}

pub async fn list_located_deleted_note_summaries(
    ctx: &Context,
) -> anyhow::Result<Vec<crate::Located<NoteListItem>>> {
    list_located_deleted_note_summaries_scoped(ctx, note_core::DirectoryScope::All).await
}

pub async fn list_located_deleted_note_summaries_scoped(
    ctx: &Context,
    scope: note_core::DirectoryScope,
) -> anyhow::Result<Vec<crate::Located<NoteListItem>>> {
    let transaction = ctx
        .storage()
        .begin(note_storage::TransactionMode::Snapshot)
        .await?;
    let result = async {
        let directory_ids = crate::directories::scope_directory_ids(transaction.as_ref(), scope)
            .await?
            .map(|ids| ids.into_iter().collect::<std::collections::HashSet<_>>());
        let notes = transaction.list_deleted_note_summaries().await?;
        let mut located = crate::directories::locate_summaries(transaction.as_ref(), notes).await?;
        if let Some(directory_ids) = directory_ids {
            located.retain(|note| directory_ids.contains(&note.location.directory_id));
        }
        Ok(located)
    }
    .await;
    crate::finish_transaction(transaction, result).await
}

pub(crate) fn parse_labels(label: Option<&str>) -> anyhow::Result<Vec<note_core::LabelSelector>> {
    Ok(label
        .map(try_parse_label_selectors)
        .transpose()?
        .unwrap_or_default())
}

/// When a directory filter is present, intersect it with labels before pagination or retrieval.
pub(crate) async fn scoped_note_ids(
    session: &dyn note_storage::StorageSession,
    scope: note_core::DirectoryScope,
    selectors: &[note_core::LabelSelector],
) -> anyhow::Result<Option<Vec<String>>> {
    let Some(directory_ids) = crate::directories::scope_directory_ids(session, scope).await? else {
        return Ok(None);
    };
    let mut note_ids = session.directory_note_ids(&directory_ids).await?;
    if !selectors.is_empty() && !note_ids.is_empty() {
        let matching = session
            .matching_note_ids(selectors)
            .await?
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        note_ids.retain(|id| matching.contains(id));
    }
    Ok(Some(note_ids))
}
