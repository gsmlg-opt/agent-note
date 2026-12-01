use note_core::{
    DirectoryBreadcrumb, DirectoryScope, Label, NoteAttachment, NoteListItem, NoteLocation,
};
use note_pipelines::{
    bulk_update_note_labels as pipeline_bulk_update_note_labels, delete_note,
    delete_note_attachment as pipeline_delete_note_attachment, get_located_note,
    get_note_attachment_by_id, list_located_note_summaries,
    put_note_attachment as pipeline_put_note_attachment, save_note_in_directory,
    search_notes_scoped, BulkUpdateNoteLabelsInput as PipelineBulkUpdateNoteLabelsInput, Context,
    ListNotesParams, Located, SaveNoteInput as PipelineSaveNoteInput,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LabelData {
    pub key: String,
    pub value: String,
    pub description: String,
    pub value_type: String,
}

impl From<Label> for LabelData {
    fn from(label: Label) -> Self {
        Self {
            key: label.key,
            value: label.value,
            description: label.description,
            value_type: label.value_type.as_str().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AttachmentMetadataData {
    pub id: String,
    pub path: String,
    pub mime: String,
    pub description: String,
}

impl From<NoteAttachment> for AttachmentMetadataData {
    fn from(attachment: NoteAttachment) -> Self {
        Self {
            id: attachment.id,
            path: attachment.path,
            mime: attachment.mime,
            description: attachment.description,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct NoteSummaryData {
    pub id: String,
    pub title: String,
    pub labels: Vec<LabelData>,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: i64,
    #[serde(flatten)]
    pub location: NoteLocation,
}

impl From<Located<NoteListItem>> for NoteSummaryData {
    fn from(Located { note, location }: Located<NoteListItem>) -> Self {
        Self {
            id: note.id,
            title: note.title,
            labels: note.labels.into_iter().map(Into::into).collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            revision: note.revision,
            location,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct NoteDetailData {
    pub id: String,
    pub title: String,
    pub content: String,
    pub attachments: Vec<AttachmentMetadataData>,
    pub labels: Vec<LabelData>,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: i64,
    #[serde(flatten)]
    pub location: NoteLocation,
    pub breadcrumbs: Vec<DirectoryBreadcrumb>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveNoteToolInput {
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub labels: Vec<(String, String)>,
}

#[derive(Debug, Serialize)]
pub struct SaveNoteToolOutput {
    pub id: String,
    pub revision: i64,
    #[serde(flatten)]
    pub location: NoteLocation,
}

pub async fn save_note_tool(
    ctx: &Context,
    input: SaveNoteToolInput,
) -> anyhow::Result<SaveNoteToolOutput> {
    save_note_tool_in_directory(ctx, input, None).await
}

pub(crate) async fn save_note_tool_in_directory(
    ctx: &Context,
    input: SaveNoteToolInput,
    directory_id: Option<String>,
) -> anyhow::Result<SaveNoteToolOutput> {
    let Located { note, location } = save_note_in_directory(
        ctx,
        PipelineSaveNoteInput {
            title: input.title,
            content: input.content,
            attachments: vec![],
            labels: input.labels,
        },
        directory_id,
    )
    .await?;
    Ok(SaveNoteToolOutput {
        id: note.id,
        revision: note.revision,
        location,
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkUpdateNoteLabelsToolInput {
    pub selector: String,
    #[serde(default)]
    pub set: Vec<(String, String)>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct BulkUpdateNoteLabelsToolOutput {
    pub matched: usize,
    pub updated: usize,
    pub unchanged: usize,
}

pub async fn bulk_update_note_labels_tool(
    ctx: &Context,
    input: BulkUpdateNoteLabelsToolInput,
) -> anyhow::Result<BulkUpdateNoteLabelsToolOutput> {
    let result = pipeline_bulk_update_note_labels(
        ctx,
        PipelineBulkUpdateNoteLabelsInput {
            selector: input.selector,
            set: input.set,
            remove: input.remove,
        },
    )
    .await?;
    Ok(BulkUpdateNoteLabelsToolOutput {
        matched: result.matched,
        updated: result.updated,
        unchanged: result.unchanged,
    })
}

pub async fn get_note_tool(ctx: &Context, id: &str) -> anyhow::Result<Option<NoteDetailData>> {
    Ok(get_located_note(ctx, id)
        .await?
        .map(|(Located { note, location }, breadcrumbs)| NoteDetailData {
            id: note.id,
            title: note.title,
            content: note.content,
            attachments: note.attachments.into_iter().map(Into::into).collect(),
            labels: note.labels.into_iter().map(Into::into).collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            revision: note.revision,
            location,
            breadcrumbs,
        }))
}

#[derive(Debug, Serialize)]
pub struct NoteLine {
    pub n: usize,
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct NoteLinesData {
    pub id: String,
    pub revision: i64,
    pub tag: String,
    pub lines: Vec<NoteLine>,
}

pub async fn read_note_lines_tool(
    ctx: &Context,
    id: &str,
) -> anyhow::Result<Option<NoteLinesData>> {
    Ok(note_pipelines::read_note_lines(ctx, id)
        .await?
        .map(|note| NoteLinesData {
            id: note.id,
            revision: note.revision,
            tag: note.tag,
            lines: note
                .lines
                .into_iter()
                .map(|line| NoteLine {
                    n: line.n,
                    text: line.text,
                })
                .collect(),
        }))
}

#[derive(Debug)]
pub struct ReplaceNoteToolInput {
    pub id: String,
    pub expected_revision: i64,
    pub title: String,
    pub content: String,
    pub attachments: Vec<NoteAttachment>,
    pub labels: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct PatchNoteToolInput {
    pub id: String,
    pub expected_revision: i64,
    pub patch: note_pipelines::PatchNoteInput,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct NoteMutationData {
    pub id: String,
    pub revision: i64,
    pub changed: bool,
}

pub async fn replace_note_tool(
    ctx: &Context,
    input: ReplaceNoteToolInput,
) -> anyhow::Result<NoteMutationData> {
    let mutation = note_pipelines::replace_note(
        ctx,
        &input.id,
        input.expected_revision,
        PipelineSaveNoteInput {
            title: input.title,
            content: input.content,
            attachments: input.attachments,
            labels: input.labels,
        },
    )
    .await?;
    Ok(NoteMutationData {
        id: mutation.id,
        revision: mutation.revision,
        changed: mutation.changed,
    })
}

pub async fn patch_note_tool(
    ctx: &Context,
    input: PatchNoteToolInput,
) -> anyhow::Result<NoteMutationData> {
    let mutation =
        note_pipelines::patch_note(ctx, &input.id, input.expected_revision, input.patch).await?;
    Ok(NoteMutationData {
        id: mutation.id,
        revision: mutation.revision,
        changed: mutation.changed,
    })
}

pub async fn delete_note_tool(
    ctx: &Context,
    id: &str,
    expected_revision: i64,
) -> anyhow::Result<bool> {
    delete_note(ctx, id, expected_revision).await
}

pub async fn list_notes_tool(
    ctx: &Context,
    limit: Option<i64>,
    offset: Option<i64>,
    label: Option<String>,
) -> anyhow::Result<Vec<NoteSummaryData>> {
    list_notes_tool_scoped(ctx, limit, offset, label, DirectoryScope::All).await
}

pub(crate) async fn list_notes_tool_scoped(
    ctx: &Context,
    limit: Option<i64>,
    offset: Option<i64>,
    label: Option<String>,
    scope: DirectoryScope,
) -> anyhow::Result<Vec<NoteSummaryData>> {
    Ok(list_located_note_summaries(
        ctx,
        ListNotesParams {
            limit,
            offset,
            label,
        },
        scope,
    )
    .await?
    .into_iter()
    .map(Into::into)
    .collect())
}

#[derive(Debug, Deserialize)]
pub struct SemanticSearchToolInput {
    pub query: String,
    pub limit: usize,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SemanticSearchToolResult {
    pub id: String,
    pub title: String,
    pub revision: i64,
    pub score: f32,
    pub labels: Vec<LabelData>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(flatten)]
    pub location: NoteLocation,
}

pub async fn semantic_search_tool(
    ctx: &Context,
    input: SemanticSearchToolInput,
) -> anyhow::Result<Vec<SemanticSearchToolResult>> {
    semantic_search_tool_scoped(ctx, input, DirectoryScope::All).await
}

pub(crate) async fn semantic_search_tool_scoped(
    ctx: &Context,
    input: SemanticSearchToolInput,
    scope: DirectoryScope,
) -> anyhow::Result<Vec<SemanticSearchToolResult>> {
    let results = search_notes_scoped(ctx, &input.query, input.limit, input.label, scope).await?;
    Ok(results
        .into_iter()
        .map(
            |Located {
                 note: result,
                 location,
             }| SemanticSearchToolResult {
                id: result.note.id,
                title: result.note.title,
                revision: result.note.revision,
                score: result.score,
                labels: result.note.labels.into_iter().map(Into::into).collect(),
                created_at: result.note.created_at,
                updated_at: result.note.updated_at,
                location,
            },
        )
        .collect())
}

#[derive(Debug)]
pub struct PutNoteAttachmentToolInput {
    pub note_id: String,
    pub expected_revision: i64,
    pub attachment_id: String,
    pub path: String,
    pub mime: String,
    pub description: String,
    pub content: Vec<u8>,
}

#[derive(Debug, Serialize)]
pub struct PutNoteAttachmentToolOutput {
    pub created: bool,
    pub revision: i64,
    pub attachment: AttachmentMetadataData,
}

pub async fn put_note_attachment_tool(
    ctx: &Context,
    input: PutNoteAttachmentToolInput,
) -> anyhow::Result<PutNoteAttachmentToolOutput> {
    let result = pipeline_put_note_attachment(
        ctx,
        &input.note_id,
        input.expected_revision,
        NoteAttachment {
            id: input.attachment_id,
            path: input.path,
            mime: input.mime,
            description: input.description,
            content: input.content,
            storage: None,
        },
    )
    .await?;
    Ok(PutNoteAttachmentToolOutput {
        created: result.created,
        revision: result.revision,
        attachment: result.attachment.into(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetNoteAttachmentContentToolInput {
    pub note_id: String,
    pub attachment_id: String,
}

#[derive(Debug)]
pub struct AttachmentContentData {
    pub attachment: AttachmentMetadataData,
    pub content: Vec<u8>,
}

pub async fn get_note_attachment_content_tool(
    ctx: &Context,
    input: GetNoteAttachmentContentToolInput,
) -> anyhow::Result<Option<AttachmentContentData>> {
    Ok(
        get_note_attachment_by_id(ctx, &input.note_id, &input.attachment_id)
            .await?
            .map(|attachment| {
                let NoteAttachment {
                    id,
                    path,
                    mime,
                    description,
                    content,
                    storage: _,
                } = attachment;
                AttachmentContentData {
                    attachment: AttachmentMetadataData {
                        id,
                        path,
                        mime,
                        description,
                    },
                    content,
                }
            }),
    )
}

pub async fn delete_note_attachment_tool(
    ctx: &Context,
    note_id: &str,
    attachment_id: &str,
    expected_revision: i64,
) -> anyhow::Result<note_pipelines::DeleteNoteAttachmentResult> {
    pipeline_delete_note_attachment(ctx, note_id, attachment_id, expected_revision).await
}
