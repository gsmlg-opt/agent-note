use crate::directory_backup::{export_directories, export_placements, DirectoryImport};
pub use crate::directory_backup::{ExportDirectory, ExportPlacement};
use crate::{enqueue_missing_chunk_embeddings, parse_label_value_type, Context};
use note_core::{
    decode_attachment_content, encode_attachment_content, validate_attachments, NoteAttachment,
};
use note_storage::{NewNote, TransactionMode};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Serialize, Deserialize)]
pub struct ExportData {
    pub version: u32,
    pub label_keys: Vec<ExportLabelKey>,
    pub notes: Vec<ExportNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directories: Option<Vec<ExportDirectory>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note_placements: Option<Vec<ExportPlacement>>,
}

#[derive(Serialize, Deserialize)]
pub struct ExportLabelKey {
    pub key: String,
    pub description: String,
    #[serde(default = "default_label_value_type")]
    pub value_type: String,
}

#[derive(Serialize, Deserialize)]
pub struct ExportNote {
    pub id: String,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<ExportAttachment>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub deleted_at: Option<i64>,
    pub labels: Vec<(String, String)>,
}

#[derive(Serialize, Deserialize)]
pub struct ExportAttachment {
    pub id: String,
    pub path: String,
    pub mime: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_base64: Option<String>,
}

impl From<NoteAttachment> for ExportAttachment {
    fn from(attachment: NoteAttachment) -> Self {
        Self {
            id: attachment.id,
            path: attachment.path,
            mime: attachment.mime,
            description: attachment.description,
            content: std::str::from_utf8(&attachment.content)
                .ok()
                .map(str::to_owned),
            content_base64: Some(encode_attachment_content(&attachment.content)),
        }
    }
}

impl ExportAttachment {
    fn into_note_attachment(self) -> anyhow::Result<NoteAttachment> {
        let content =
            decode_attachment_content(self.content.as_deref(), self.content_base64.as_deref())
                .map_err(|error| {
                    anyhow::anyhow!("invalid content for attachment {}: {error}", self.id)
                })?;
        Ok(NoteAttachment {
            id: self.id,
            path: self.path,
            mime: self.mime,
            description: self.description,
            content,
            storage: None,
        })
    }
}

#[derive(Debug, Default)]
pub struct ImportStats {
    pub notes_added: usize,
    pub notes_skipped: usize,
    pub label_keys_added: usize,
    pub embedding_jobs_queued: usize,
    pub directories_added: usize,
    pub directories_reused: usize,
    pub placements_added: usize,
}

struct PublishedImportNote {
    note: ExportNote,
    attachments: crate::generated_attachments::PublishedAttachmentSet,
}

pub async fn export_data(ctx: &Context) -> anyhow::Result<ExportData> {
    let transaction = ctx.storage().begin(TransactionMode::Snapshot).await?;
    let result = async {
        let label_keys = transaction
            .list_label_keys()
            .await?
            .into_iter()
            .map(|label_key| ExportLabelKey {
                key: label_key.key,
                description: label_key.description,
                value_type: label_key.value_type.as_str().to_string(),
            })
            .collect();
        let notes = transaction.list_all_notes().await?;
        let note_ids = notes.iter().map(|note| note.id.clone()).collect::<Vec<_>>();
        let directories = export_directories(transaction.as_ref()).await?;
        let placements = export_placements(transaction.as_ref(), &note_ids).await?;
        Ok((label_keys, notes, directories, placements))
    }
    .await;
    let (label_keys, mut notes, directories, note_placements) =
        crate::finish_transaction(transaction, result).await?;
    for note in &mut notes {
        crate::hydrate_note_attachments(ctx, note).await?;
    }
    let notes = notes
        .into_iter()
        .map(|note| ExportNote {
            id: note.id,
            title: note.title,
            content: note.content,
            attachments: note
                .attachments
                .into_iter()
                .map(ExportAttachment::from)
                .collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            deleted_at: note.deleted_at,
            labels: note
                .labels
                .into_iter()
                .map(|label| (label.key, label.value))
                .collect(),
        })
        .collect();

    Ok(ExportData {
        version: 3,
        label_keys,
        notes,
        directories: Some(directories),
        note_placements: Some(note_placements),
    })
}

pub async fn import_data(ctx: &Context, data: ExportData) -> anyhow::Result<ImportStats> {
    let ExportData {
        version,
        label_keys,
        notes,
        directories,
        note_placements,
    } = data;
    let directory_import = match version {
        1 | 2 => DirectoryImport::default(),
        3 => DirectoryImport::validate(
            directories.ok_or_else(|| anyhow::anyhow!("version 3 backup requires directories"))?,
            note_placements
                .ok_or_else(|| anyhow::anyhow!("version 3 backup requires note_placements"))?,
            &notes,
        )?,
        _ => anyhow::bail!("unsupported export version: {version}"),
    };
    let session = ctx.storage().session().await?;
    let mut stats = ImportStats::default();
    let mut seen_note_ids = HashSet::new();
    let mut candidate_notes = Vec::new();
    let mut existing_v3_notes = Vec::new();

    for note in notes {
        if !seen_note_ids.insert(note.id.clone()) {
            stats.notes_skipped += 1;
            continue;
        }
        match session.note_exists(&note.id).await {
            Ok(true) => {
                if version == 3 {
                    existing_v3_notes.push(note.id);
                }
                stats.notes_skipped += 1;
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                return Err(error.into());
            }
        }
        candidate_notes.push(note);
    }
    drop(session);

    let mut published_notes = Vec::with_capacity(candidate_notes.len());
    for mut note in candidate_notes {
        let encoded_attachments = std::mem::take(&mut note.attachments);
        let attachments = match encoded_attachments
            .into_iter()
            .map(ExportAttachment::into_note_attachment)
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(attachments) => attachments,
            Err(error) => {
                return Err(cleanup_import_notes(ctx, published_notes, error).await);
            }
        };
        if let Err(error) = validate_attachments(&attachments) {
            return Err(cleanup_import_notes(ctx, published_notes, error.into()).await);
        }
        let published = match crate::generated_attachments::publish_generated_attachments(
            ctx.attachments(),
            &note.id,
            &attachments,
        )
        .await
        {
            Ok(published) => published,
            Err(error) => {
                return Err(cleanup_import_notes(ctx, published_notes, error).await);
            }
        };
        published_notes.push(PublishedImportNote {
            note,
            attachments: published,
        });
    }

    let transaction = match ctx.storage().begin(TransactionMode::Immediate).await {
        Ok(transaction) => transaction,
        Err(error) => {
            return Err(cleanup_import_notes(ctx, published_notes, error.into()).await);
        }
    };
    let mut inserted = Vec::with_capacity(published_notes.len());
    let transaction_result = async {
        for id in &existing_v3_notes {
            // A preflight skip had no attachment objects prepared. A purge during preflight
            // must fail the import atomically so a fresh attempt can restore the entire note.
            anyhow::ensure!(
                transaction.note_exists(id).await?,
                "note {id} was removed while preparing the backup import; retry the import"
            );
        }
        (stats.directories_added, stats.directories_reused) =
            directory_import.persist(transaction.as_ref()).await?;
        // Re-read the label catalog after acquiring the writer lock; a concurrent import or
        // save may have created a key while attachment objects were being uploaded.
        let mut known_keys: HashSet<_> = transaction
            .list_label_keys()
            .await?
            .into_iter()
            .map(|label_key| label_key.key)
            .collect();
        for label_key in label_keys {
            if known_keys.insert(label_key.key.clone()) {
                let value_type = parse_label_value_type(&label_key.value_type)?;
                transaction
                    .insert_label_key_with_type(&label_key.key, &label_key.description, value_type)
                    .await?;
                stats.label_keys_added += 1;
            }
        }

        for published in &published_notes {
            let note = &published.note;
            if transaction.note_exists(&note.id).await? {
                stats.notes_skipped += 1;
                inserted.push(false);
                continue;
            }

            for (key, _) in &note.labels {
                if !key.is_empty() && known_keys.insert(key.clone()) {
                    transaction.insert_label_key(key, "").await?;
                    stats.label_keys_added += 1;
                }
            }

            transaction
                .insert_note(NewNote {
                    id: &note.id,
                    title: &note.title,
                    content: &note.content,
                    attachments: &published.attachments.metadata,
                    created_at: note.created_at,
                    updated_at: note.updated_at,
                    note_revision: 1,
                    deleted_at: note.deleted_at,
                })
                .await?;
            for (key, value) in &note.labels {
                transaction.attach_label(&note.id, key, value).await?;
            }
            if let Some(location) = directory_import.placements.get(&note.id) {
                if !transaction.set_note_location(&note.id, location, 0).await? {
                    return Err(crate::unexpected_cas());
                }
                stats.placements_added += 1;
            }
            crate::sync::capture_imported_note(ctx, transaction.as_ref(), &note.id).await?;
            stats.notes_added += 1;
            inserted.push(true);
        }
        anyhow::Ok(())
    }
    .await;

    match transaction_result {
        Ok(()) => {
            if let Err(error) = transaction.commit().await {
                return Err(anyhow::Error::from(error).context(
                    "import transaction commit failed; generated attachment objects retained because commit outcome is unknown",
                ));
            }
        }
        Err(error) => match transaction.rollback().await {
            Ok(()) => return Err(cleanup_import_notes(ctx, published_notes, error).await),
            Err(rollback_error) => {
                return Err(error.context(format!(
                    "import transaction rollback failed; generated attachment objects retained because rollback outcome is unknown: {rollback_error}"
                )))
            }
        },
    }

    for (published, was_inserted) in published_notes.into_iter().zip(inserted) {
        if !was_inserted {
            published
                .attachments
                .cleanup_best_effort(ctx.attachments())
                .await;
        }
    }

    if stats.directories_added > 0 || stats.placements_added > 0 {
        ctx.notify_directory_mutated();
    }
    if stats.notes_added > 0 || version < 3 {
        stats.embedding_jobs_queued = enqueue_missing_chunk_embeddings(ctx).await?;
    }
    Ok(stats)
}

pub async fn export_json(ctx: &Context) -> anyhow::Result<String> {
    let data = export_data(ctx).await?;
    serde_json::to_string_pretty(&data).map_err(anyhow::Error::new)
}

pub fn create_backup_archive(data: &ExportData) -> anyhow::Result<Vec<u8>> {
    let json = serde_json::to_vec_pretty(data)?;
    let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut archive = tar::Builder::new(encoder);
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(json.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    );
    header.set_cksum();
    archive.append_data(&mut header, "notes.json", io::Cursor::new(json))?;
    archive.finish()?;
    let encoder = archive.into_inner()?;
    encoder.finish().map_err(anyhow::Error::new)
}

pub async fn import_json(ctx: &Context, input: &str) -> anyhow::Result<ImportStats> {
    let data: ExportData = serde_json::from_str(input)?;
    import_data(ctx, data).await
}

fn default_label_value_type() -> String {
    "text".to_string()
}

async fn cleanup_import_notes(
    ctx: &Context,
    published_notes: Vec<PublishedImportNote>,
    mut primary: anyhow::Error,
) -> anyhow::Error {
    for published in published_notes {
        primary = published
            .attachments
            .cleanup_with_primary(ctx.attachments(), primary)
            .await;
    }
    primary
}
