use crate::context::Context;
use note_core::Note;

pub async fn get_note(ctx: &Context, id: &str) -> anyhow::Result<Option<Note>> {
    let session = ctx.storage().session().await?;
    let note = session.get_note(id).await?;
    drop(session);
    let Some(mut note) = note else {
        return Ok(None);
    };
    crate::hydrate_note_attachments(ctx, &mut note).await?;
    Ok(Some(note))
}

pub async fn get_note_metadata(ctx: &Context, id: &str) -> anyhow::Result<Option<Note>> {
    let session = ctx.storage().session().await?;
    Ok(session.get_note(id).await?)
}

pub async fn get_note_markdown(ctx: &Context, id: &str) -> anyhow::Result<Option<String>> {
    let session = ctx.storage().session().await?;
    Ok(session.get_note_content(id).await?)
}

pub async fn get_located_note(
    ctx: &Context,
    id: &str,
) -> anyhow::Result<Option<(crate::Located<Note>, Vec<note_core::DirectoryBreadcrumb>)>> {
    let transaction = ctx
        .storage()
        .begin(note_storage::TransactionMode::Snapshot)
        .await?;
    let result = async {
        let Some(note) = transaction.get_note(id).await? else {
            return Ok(None);
        };
        let mut locations = transaction.note_locations(&[note.id.clone()]).await?;
        let location = locations.remove(id).unwrap_or_default();
        let tree = crate::load_directory_tree(transaction.as_ref()).await?;
        let breadcrumbs = tree.breadcrumbs(&location.directory_id);
        if breadcrumbs.is_empty() {
            return Err(note_storage::StorageError::new(
                note_storage::StorageErrorKind::Corrupt,
                "note placement references a missing directory",
            )
            .into());
        }
        Ok(Some((crate::Located { note, location }, breadcrumbs)))
    }
    .await;
    crate::finish_transaction(transaction, result).await
}
