use crate::directories_api::{DirectoryApiError, DirectoryBreadcrumbDto};
use axum::{
    body::Body,
    extract::{
        rejection::{JsonRejection, QueryRejection},
        FromRef, FromRequest, FromRequestParts, Path, Query, Request, State,
    },
    http::{header, request::Parts, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get as route_get,
    Json,
};
use note_core::{DirectoryScope, Note, NoteAttachment, NoteListItem};
use note_pipelines::{
    batch_delete_notes, batch_update_note_labels, bulk_update_note_labels,
    category_label_summaries, count_notes, count_notes_scoped, delete_note,
    embedding_dashboard_status, get_located_note, get_note_attachment, get_note_markdown,
    label_note_counts, list_label_keys, list_located_deleted_note_summaries_scoped,
    list_located_note_summaries, list_note_summaries, normalized_list_limit,
    normalized_list_offset, parse_directory_scope, permanently_delete_note, restore_notes,
    save_note_in_directory, search_notes_scoped, update_note, BatchDeleteNotesInput,
    BatchLabelAction, BatchNoteTarget, BatchNoteTargetsValidationError, BatchUpdateNoteLabelsInput,
    BulkUpdateNoteLabelsInput, BulkUpdateNoteLabelsValidationError, Context, DirectoryError,
    ListNotesParams, Located, NoteMutationNotifier, RestoreNoteInput, SaveNoteInput,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    hash::{Hash, Hasher},
    sync::{
        atomic::{AtomicU64, Ordering as AtomicOrdering},
        Arc, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, RwLock};
use utoipa::OpenApi;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

const DASHBOARD_CACHE_TTL: Duration = Duration::from_secs(10);

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SaveNoteRequest {
    pub title: String,
    pub content: String,
    #[serde(default)]
    #[schema(default = json!([]))]
    pub attachments: Vec<AttachmentRequest>,
    #[serde(default)]
    #[schema(schema_with = crate::openapi::label_pairs_with_empty_default_schema)]
    pub labels: Vec<(String, String)>,
    /// Omit to create an unfiled note.
    pub directory_id: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateNoteRequest {
    pub expected_revision: i64,
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentRequest>,
    #[serde(default)]
    pub labels: Vec<(String, String)>,
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct ExpectedRevisionQuery {
    /// Revision returned by the latest read of this note.
    expected_revision: i64,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct NoteMutationApiError {
    pub code: String,
    pub message: String,
    #[schema(example = json!({}))]
    pub details: serde_json::Value,
    pub retryable: bool,
    #[serde(skip)]
    #[schema(ignore)]
    status: StatusCode,
}

impl NoteMutationApiError {
    fn expected_revision_required() -> Self {
        Self {
            code: "expected_revision_required".into(),
            message: "expected_revision is required".into(),
            details: serde_json::json!({}),
            retryable: false,
            status: StatusCode::BAD_REQUEST,
        }
    }

    fn invalid_input(message: impl Into<String>) -> Self {
        Self {
            code: "invalid_input".into(),
            message: message.into(),
            details: serde_json::json!({}),
            retryable: false,
            status: StatusCode::BAD_REQUEST,
        }
    }

    fn not_found(note_id: impl Into<String>) -> Self {
        Self {
            code: "not_found".into(),
            message: "note not found".into(),
            details: serde_json::json!({"note_id": note_id.into()}),
            retryable: false,
            status: StatusCode::NOT_FOUND,
        }
    }

    fn storage_failure() -> Self {
        Self {
            code: "storage_failure".into(),
            message: "note storage operation failed".into(),
            details: serde_json::json!({}),
            retryable: true,
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    fn from_anyhow(error: anyhow::Error) -> Self {
        if let Some(error) = top_level_error::<note_pipelines::NoteMutationError>(&error) {
            return Self::from(error.clone());
        }
        if top_level_error::<BatchNoteTargetsValidationError>(&error).is_some()
            || top_level_error::<note_core::ValidationError>(&error).is_some()
            || top_level_error::<note_core::LabelKeyValidationError>(&error).is_some()
        {
            return Self::invalid_input(error.to_string());
        }
        Self::storage_failure()
    }
}

fn top_level_error<T>(error: &anyhow::Error) -> Option<&T>
where
    T: std::error::Error + Send + Sync + 'static,
{
    error.chain().next().and_then(|error| error.downcast_ref())
}

impl From<note_pipelines::NoteMutationError> for NoteMutationApiError {
    fn from(error: note_pipelines::NoteMutationError) -> Self {
        let (message, status) = match &error {
            note_pipelines::NoteMutationError::NotFound(_) => {
                ("note not found", StatusCode::NOT_FOUND)
            }
            note_pipelines::NoteMutationError::StaleRevision { .. } => {
                ("the note changed after it was read", StatusCode::CONFLICT)
            }
            note_pipelines::NoteMutationError::StaleContentTag { .. } => (
                "the note content changed after it was read",
                StatusCode::CONFLICT,
            ),
        };
        Self {
            code: error.code().into(),
            message: message.into(),
            details: serde_json::to_value(error.details())
                .unwrap_or_else(|_| serde_json::json!({})),
            retryable: error.retryable(),
            status,
        }
    }
}

impl IntoResponse for NoteMutationApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self)).into_response()
    }
}

struct NoteJson<T>(T);

impl<S, T> FromRequest<S> for NoteJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = NoteMutationApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Json::<T>::from_request(request, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(note_json_rejection)
    }
}

fn note_json_rejection(rejection: JsonRejection) -> NoteMutationApiError {
    if rejection
        .body_text()
        .contains("missing field `expected_revision`")
    {
        NoteMutationApiError::expected_revision_required()
    } else {
        NoteMutationApiError::invalid_input("Invalid JSON request body")
    }
}

struct NoteQuery<T>(T);

impl<S, T> FromRequestParts<S> for NoteQuery<T>
where
    S: Send + Sync,
    T: DeserializeOwned,
{
    type Rejection = NoteMutationApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| Self(value))
            .map_err(note_query_rejection)
    }
}

fn note_query_rejection(rejection: QueryRejection) -> NoteMutationApiError {
    if rejection.body_text().contains("expected_revision") {
        NoteMutationApiError::expected_revision_required()
    } else {
        NoteMutationApiError::invalid_input("Invalid query parameters")
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(
    description = "Each attachment request requires at least one of content or content_base64. If both are present, they must decode to identical bytes."
)]
pub struct AttachmentRequest {
    pub id: String,
    pub path: String,
    pub mime: String,
    #[serde(default)]
    #[schema(default = "")]
    pub description: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    #[schema(
        content_encoding = "base64",
        content_media_type = "application/octet-stream"
    )]
    pub content_base64: Option<String>,
}

struct AttachmentRequestDocumentation;

impl utoipa::PartialSchema for AttachmentRequestDocumentation {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        let content_requirement = utoipa::openapi::schema::AnyOfBuilder::new()
            .item(
                utoipa::openapi::schema::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::Object)
                    .property(
                        "content",
                        utoipa::openapi::schema::Object::with_type(
                            utoipa::openapi::schema::Type::String,
                        ),
                    )
                    .required("content"),
            )
            .item(
                utoipa::openapi::schema::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::Object)
                    .property(
                        "content_base64",
                        utoipa::openapi::schema::Object::with_type(
                            utoipa::openapi::schema::Type::String,
                        ),
                    )
                    .required("content_base64"),
            );

        utoipa::openapi::schema::AllOfBuilder::new()
            .item(<AttachmentRequest as utoipa::PartialSchema>::schema())
            .item(content_requirement)
            .into()
    }
}

impl utoipa::ToSchema for AttachmentRequestDocumentation {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("AttachmentRequest")
    }
}

#[derive(utoipa::ToSchema)]
#[schema(as = SaveNoteRequest)]
#[allow(dead_code)]
struct SaveNoteRequestDocumentation {
    title: String,
    content: String,
    #[schema(default = json!([]), required = false)]
    attachments: Vec<AttachmentRequestDocumentation>,
    #[schema(
        schema_with = crate::openapi::label_pairs_with_empty_default_schema,
        required = false
    )]
    labels: Vec<(String, String)>,
    /// Omit to create an unfiled note.
    directory_id: Option<String>,
}

#[derive(utoipa::ToSchema)]
#[schema(as = UpdateNoteRequest)]
#[allow(dead_code)]
struct UpdateNoteRequestDocumentation {
    expected_revision: i64,
    title: String,
    content: String,
    #[schema(default = json!([]), required = false)]
    attachments: Vec<AttachmentRequestDocumentation>,
    #[schema(
        schema_with = crate::openapi::label_pairs_with_empty_default_schema,
        required = false
    )]
    labels: Vec<(String, String)>,
}

impl TryFrom<AttachmentRequest> for NoteAttachment {
    type Error = note_core::AttachmentContentError;

    fn try_from(attachment: AttachmentRequest) -> Result<Self, Self::Error> {
        let content = note_core::decode_attachment_content(
            attachment.content.as_deref(),
            attachment.content_base64.as_deref(),
        )?;
        Ok(Self {
            id: attachment.id,
            path: attachment.path,
            mime: attachment.mime,
            description: attachment.description,
            content,
            storage: None,
        })
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SaveNoteResponse {
    pub id: String,
    pub directory_id: String,
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BulkUpdateNoteLabelsRequest {
    #[schema(min_length = 1)]
    selector: String,
    #[serde(default)]
    #[schema(
        schema_with = crate::openapi::label_pairs_with_empty_default_schema,
        required = false
    )]
    set: Vec<(String, String)>,
    #[serde(default)]
    #[schema(default = json!([]), required = false)]
    remove: Vec<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct BulkUpdateNoteLabelsResponse {
    matched: usize,
    updated: usize,
    unchanged: usize,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BatchNoteTargetRequest {
    id: String,
    expected_revision: i64,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum BatchLabelActionRequest {
    Add {
        key: String,
        value: String,
    },
    Update {
        from_key: String,
        key: String,
        value: String,
    },
    Remove {
        key: String,
    },
}

struct BatchLabelActionAddRequest;
struct BatchLabelActionUpdateRequest;
struct BatchLabelActionRemoveRequest;

fn batch_label_action_variant_schema(
    kind: &str,
    fields: &[&str],
) -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
    use utoipa::openapi::schema::{AdditionalProperties, ObjectBuilder, Type};

    let mut schema = ObjectBuilder::new()
        .schema_type(Type::Object)
        .additional_properties(Some(AdditionalProperties::FreeForm(false)))
        .property(
            "type",
            ObjectBuilder::new()
                .schema_type(Type::String)
                .enum_values(Some([kind])),
        )
        .required("type");
    for field in fields {
        schema = schema
            .property(*field, ObjectBuilder::new().schema_type(Type::String))
            .required(*field);
    }
    schema.into()
}

macro_rules! batch_label_action_schema {
    ($type:ident, $name:literal, $kind:literal, [$($field:literal),* $(,)?]) => {
        impl utoipa::PartialSchema for $type {
            fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                batch_label_action_variant_schema($kind, &[$($field),*])
            }
        }

        impl utoipa::ToSchema for $type {
            fn name() -> std::borrow::Cow<'static, str> {
                std::borrow::Cow::Borrowed($name)
            }
        }
    };
}

batch_label_action_schema!(
    BatchLabelActionAddRequest,
    "BatchLabelActionAddRequest",
    "add",
    ["key", "value"]
);
batch_label_action_schema!(
    BatchLabelActionUpdateRequest,
    "BatchLabelActionUpdateRequest",
    "update",
    ["from_key", "key", "value"]
);
batch_label_action_schema!(
    BatchLabelActionRemoveRequest,
    "BatchLabelActionRemoveRequest",
    "remove",
    ["key"]
);

impl utoipa::PartialSchema for BatchLabelActionRequest {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::{
            schema::{Discriminator, OneOfBuilder},
            Ref,
        };

        OneOfBuilder::new()
            .item(Ref::from_schema_name(
                <BatchLabelActionAddRequest as utoipa::ToSchema>::name(),
            ))
            .item(Ref::from_schema_name(
                <BatchLabelActionUpdateRequest as utoipa::ToSchema>::name(),
            ))
            .item(Ref::from_schema_name(
                <BatchLabelActionRemoveRequest as utoipa::ToSchema>::name(),
            ))
            .discriminator(Some(Discriminator::with_mapping(
                "type",
                [
                    ("add", "#/components/schemas/BatchLabelActionAddRequest"),
                    (
                        "update",
                        "#/components/schemas/BatchLabelActionUpdateRequest",
                    ),
                    (
                        "remove",
                        "#/components/schemas/BatchLabelActionRemoveRequest",
                    ),
                ],
            )))
            .into()
    }
}

impl utoipa::ToSchema for BatchLabelActionRequest {
    fn name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("BatchLabelActionRequest")
    }

    fn schemas(
        schemas: &mut Vec<(
            String,
            utoipa::openapi::RefOr<utoipa::openapi::schema::Schema>,
        )>,
    ) {
        for (name, schema) in [
            (
                <BatchLabelActionAddRequest as utoipa::ToSchema>::name().into_owned(),
                <BatchLabelActionAddRequest as utoipa::PartialSchema>::schema(),
            ),
            (
                <BatchLabelActionUpdateRequest as utoipa::ToSchema>::name().into_owned(),
                <BatchLabelActionUpdateRequest as utoipa::PartialSchema>::schema(),
            ),
            (
                <BatchLabelActionRemoveRequest as utoipa::ToSchema>::name().into_owned(),
                <BatchLabelActionRemoveRequest as utoipa::PartialSchema>::schema(),
            ),
        ] {
            schemas.push((name, schema));
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BatchUpdateNoteLabelsRequest {
    #[schema(min_items = 1, max_items = 1000)]
    notes: Vec<BatchNoteTargetRequest>,
    action: BatchLabelActionRequest,
}

#[derive(Serialize, utoipa::ToSchema)]
struct BatchUpdateNoteLabelsResponse {
    requested: usize,
    updated: usize,
    unchanged: usize,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BatchDeleteNotesRequest {
    #[schema(min_items = 1, max_items = 1000)]
    notes: Vec<BatchNoteTargetRequest>,
}

#[derive(Serialize, utoipa::ToSchema)]
struct BatchDeleteNotesResponse {
    requested: usize,
    deleted: usize,
}

impl From<BatchNoteTargetRequest> for BatchNoteTarget {
    fn from(request: BatchNoteTargetRequest) -> Self {
        Self {
            id: request.id,
            expected_revision: request.expected_revision,
        }
    }
}

impl From<BatchLabelActionRequest> for BatchLabelAction {
    fn from(request: BatchLabelActionRequest) -> Self {
        match request {
            BatchLabelActionRequest::Add { key, value } => Self::Add { key, value },
            BatchLabelActionRequest::Update {
                from_key,
                key,
                value,
            } => Self::Update {
                from_key,
                key,
                value,
            },
            BatchLabelActionRequest::Remove { key } => Self::Remove { key },
        }
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct RenderRequest {
    pub content: String,
    #[serde(default)]
    pub attachment_base: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct NoteDto {
    pub id: String,
    pub title: String,
    pub content: String,
    pub attachments: Vec<AttachmentMetadataResponse>,
    #[schema(schema_with = crate::openapi::label_pairs_schema)]
    pub labels: Vec<(String, String)>,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: i64,
    /// Directory ID returned when opening a note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory_id: Option<String>,
    /// Revision for directory moves, independent of the content revision.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement_revision: Option<i64>,
    pub placement_updated_at: Option<i64>,
    /// Directory path returned when opening a note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) breadcrumbs: Option<Vec<DirectoryBreadcrumbDto>>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct AttachmentMetadataResponse {
    pub id: String,
    pub path: String,
    pub mime: String,
    #[schema(default = "")]
    pub description: String,
}

impl From<NoteAttachment> for AttachmentMetadataResponse {
    fn from(attachment: NoteAttachment) -> Self {
        Self {
            id: attachment.id,
            path: attachment.path,
            mime: attachment.mime,
            description: attachment.description,
        }
    }
}

impl From<Note> for NoteDto {
    fn from(note: Note) -> Self {
        Self {
            id: note.id,
            title: note.title,
            content: note.content,
            attachments: note.attachments.into_iter().map(Into::into).collect(),
            labels: note
                .labels
                .iter()
                .map(|label| (label.key.clone(), label.value.clone()))
                .collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            revision: note.revision,
            directory_id: None,
            placement_revision: None,
            placement_updated_at: None,
            breadcrumbs: None,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct NoteListDto {
    pub id: String,
    pub title: String,
    #[schema(schema_with = crate::openapi::label_pairs_schema)]
    pub labels: Vec<(String, String)>,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: i64,
    pub directory_id: String,
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

impl From<Located<NoteListItem>> for NoteListDto {
    fn from(Located { note, location }: Located<NoteListItem>) -> Self {
        Self {
            id: note.id,
            title: note.title,
            labels: note
                .labels
                .iter()
                .map(|label| (label.key.clone(), label.value.clone()))
                .collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            revision: note.revision,
            directory_id: location.directory_id,
            placement_revision: location.placement_revision,
            placement_updated_at: location.placement_updated_at,
        }
    }
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct TrashNoteDto {
    pub id: String,
    pub title: String,
    #[schema(schema_with = crate::openapi::label_pairs_schema)]
    pub labels: Vec<(String, String)>,
    pub created_at: i64,
    pub updated_at: i64,
    pub deleted_at: i64,
    pub revision: i64,
    pub directory_id: String,
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

impl From<Located<NoteListItem>> for TrashNoteDto {
    fn from(Located { note, location }: Located<NoteListItem>) -> Self {
        Self {
            id: note.id,
            title: note.title,
            labels: note
                .labels
                .iter()
                .map(|label| (label.key.clone(), label.value.clone()))
                .collect(),
            created_at: note.created_at,
            updated_at: note.updated_at,
            deleted_at: note
                .deleted_at
                .expect("trash queries only return deleted notes"),
            revision: note.revision,
            directory_id: location.directory_id,
            placement_revision: location.placement_revision,
            placement_updated_at: location.placement_updated_at,
        }
    }
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardLabelDto {
    pub key: String,
    pub description: String,
    #[schema(schema_with = crate::openapi::label_value_type_schema)]
    pub value_type: String,
    pub count: usize,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardNoteDto {
    pub id: String,
    pub title: String,
    pub updated_at: i64,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardEmbeddingNoteDto {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardCategoryValueDto {
    pub value: String,
    pub count: usize,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardCategoryDto {
    pub key: String,
    pub description: String,
    pub values: Vec<DashboardCategoryValueDto>,
}

#[derive(Clone, Serialize, utoipa::ToSchema)]
pub struct DashboardDto {
    pub note_count: usize,
    pub embedded_note_count: usize,
    pub embedding_note: Option<DashboardEmbeddingNoteDto>,
    pub label_count: usize,
    pub last_updated_at: Option<i64>,
    pub labels: Vec<DashboardLabelDto>,
    pub categories: Vec<DashboardCategoryDto>,
    pub recent_updates: Vec<DashboardNoteDto>,
}

#[derive(Clone)]
struct DashboardCacheEntry {
    expires_at: Instant,
    generation: u64,
    context: Weak<Context>,
    base_hash: u64,
    value: DashboardDto,
}

static DASHBOARD_CACHE: OnceLock<RwLock<Option<DashboardCacheEntry>>> = OnceLock::new();
static DASHBOARD_CACHE_GENERATION: AtomicU64 = AtomicU64::new(0);
static DASHBOARD_CACHE_FILL: OnceLock<Mutex<()>> = OnceLock::new();

#[cfg(test)]
static DASHBOARD_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
static BULK_DASHBOARD_CACHE_INVALIDATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static DASHBOARD_FULL_LOADS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static DASHBOARD_LOAD_TEST_CONTEXT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
#[cfg(test)]
static DASHBOARD_LOAD_TEST_GENERATION: AtomicU64 = AtomicU64::new(u64::MAX);

pub struct DashboardCacheInvalidator;

impl NoteMutationNotifier for DashboardCacheInvalidator {
    fn note_mutated(&self) {
        invalidate_dashboard_cache();
        #[cfg(test)]
        BULK_DASHBOARD_CACHE_INVALIDATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

fn dashboard_cache() -> &'static RwLock<Option<DashboardCacheEntry>> {
    DASHBOARD_CACHE.get_or_init(|| RwLock::new(None))
}

fn dashboard_cache_fill() -> &'static Mutex<()> {
    DASHBOARD_CACHE_FILL.get_or_init(|| Mutex::new(()))
}

fn dashboard_cache_generation() -> u64 {
    DASHBOARD_CACHE_GENERATION.load(AtomicOrdering::Acquire)
}

pub(crate) fn invalidate_dashboard_cache() {
    DASHBOARD_CACHE_GENERATION.fetch_add(1, AtomicOrdering::AcqRel);
    if let Some(cache) = DASHBOARD_CACHE.get() {
        if let Ok(mut guard) = cache.try_write() {
            *guard = None;
        }
    }
}

fn dashboard_context_matches(entry: &DashboardCacheEntry, context: &Arc<Context>) -> bool {
    Weak::ptr_eq(&entry.context, &Arc::downgrade(context))
}

#[cfg(test)]
async fn cached_dashboard(now: Instant, context: &Arc<Context>) -> Option<DashboardDto> {
    let generation = dashboard_cache_generation();
    dashboard_cache()
        .read()
        .await
        .as_ref()
        .filter(|entry| {
            entry.generation == generation
                && dashboard_context_matches(entry, context)
                && entry.expires_at > now
        })
        .map(|entry| entry.value.clone())
}

async fn cached_dashboard_identity(now: Instant, context: &Arc<Context>) -> Option<(u64, u64)> {
    let generation = dashboard_cache_generation();
    dashboard_cache()
        .read()
        .await
        .as_ref()
        .filter(|entry| {
            entry.generation == generation
                && dashboard_context_matches(entry, context)
                && entry.expires_at > now
        })
        .map(|entry| (entry.generation, entry.base_hash))
}

async fn cached_dashboard_for_generation(
    now: Instant,
    generation: u64,
    context: &Arc<Context>,
) -> Option<DashboardDto> {
    dashboard_cache()
        .read()
        .await
        .as_ref()
        .filter(|entry| {
            entry.generation == generation
                && dashboard_context_matches(entry, context)
                && entry.expires_at > now
        })
        .map(|entry| entry.value.clone())
}

async fn publish_dashboard_cache(generation: u64, context: Weak<Context>, value: DashboardDto) {
    if dashboard_cache_generation() != generation {
        return;
    }

    let mut cache = dashboard_cache().write().await;
    if dashboard_cache_generation() == generation {
        *cache = Some(DashboardCacheEntry {
            expires_at: Instant::now() + DASHBOARD_CACHE_TTL,
            generation,
            context,
            base_hash: dashboard_base_hash(&value),
            value,
        });
    }
}

async fn load_dashboard(
    ctx: &Context,
    generation: u64,
    context_id: usize,
) -> anyhow::Result<DashboardDto> {
    #[cfg(not(test))]
    let _ = (generation, context_id);
    #[cfg(test)]
    {
        if DASHBOARD_LOAD_TEST_CONTEXT.load(std::sync::atomic::Ordering::SeqCst) == context_id {
            let observed = DASHBOARD_LOAD_TEST_GENERATION
                .compare_exchange(
                    u64::MAX,
                    generation,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                )
                .map(|_| generation)
                .unwrap_or_else(|observed| observed);
            if observed == generation {
                DASHBOARD_FULL_LOADS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    let note_count = count_notes(ctx, None).await?;
    let labels = list_label_keys(ctx).await?;
    let label_count = labels.len();
    let label_counts = label_note_counts(ctx)
        .await?
        .into_iter()
        .collect::<HashMap<_, _>>();
    let mut labels = labels
        .into_iter()
        .map(|label| DashboardLabelDto {
            count: *label_counts.get(&label.key).unwrap_or(&0),
            key: label.key,
            description: label.description,
            value_type: label.value_type.as_str().to_string(),
        })
        .collect::<Vec<_>>();
    labels.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.key.cmp(&b.key)));

    let recent = list_note_summaries(
        ctx,
        ListNotesParams {
            limit: Some(5),
            offset: Some(0),
            label: None,
        },
    )
    .await?;
    let recent_updates = recent
        .into_iter()
        .map(|note| DashboardNoteDto {
            id: note.id,
            title: note.title,
            updated_at: note.updated_at,
        })
        .collect::<Vec<_>>();
    let last_updated_at = recent_updates.first().map(|note| note.updated_at);
    let categories = category_label_summaries(ctx)
        .await?
        .into_iter()
        .map(|category| DashboardCategoryDto {
            key: category.key,
            description: category.description,
            values: category
                .values
                .into_iter()
                .map(|value| DashboardCategoryValueDto {
                    value: value.value,
                    count: value.count,
                })
                .collect(),
        })
        .collect();

    let mut dashboard = DashboardDto {
        note_count,
        embedded_note_count: 0,
        embedding_note: None,
        label_count,
        last_updated_at,
        labels,
        categories,
        recent_updates,
    };
    refresh_dashboard_embedding_status(ctx, &mut dashboard).await?;
    Ok(dashboard)
}

async fn dashboard_embedding(
    ctx: &Context,
) -> anyhow::Result<(usize, Option<DashboardEmbeddingNoteDto>)> {
    let status = embedding_dashboard_status(ctx).await?;
    Ok((
        status.embedded_note_count,
        status
            .processing_note
            .map(|note| DashboardEmbeddingNoteDto {
                id: note.id,
                title: note.title,
            }),
    ))
}

fn apply_dashboard_embedding(
    dashboard: &mut DashboardDto,
    embedded_note_count: usize,
    embedding_note: Option<DashboardEmbeddingNoteDto>,
) {
    dashboard.embedded_note_count = embedded_note_count;
    dashboard.embedding_note = embedding_note;
}

fn dashboard_etag(
    base_hash: u64,
    embedded_note_count: usize,
    embedding_note: Option<&DashboardEmbeddingNoteDto>,
) -> String {
    let mut hasher = DefaultHasher::new();
    base_hash.hash(&mut hasher);
    embedded_note_count.hash(&mut hasher);
    embedding_note
        .map(|note| (&note.id, &note.title))
        .hash(&mut hasher);
    format!("\"dashboard-{:016x}\"", hasher.finish())
}

fn dashboard_base_hash(dashboard: &DashboardDto) -> u64 {
    let mut hasher = DefaultHasher::new();
    if let Ok(serialized) = serde_json::to_vec(dashboard) {
        serialized.hash(&mut hasher);
    }
    hasher.finish()
}

fn not_modified_dashboard_response(etag: &str) -> Result<Response, (StatusCode, String)> {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, etag)
        .body(Body::empty())
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

fn dashboard_json_response(
    dashboard: &DashboardDto,
    etag: &str,
) -> Result<Response, (StatusCode, String)> {
    let body = serde_json::to_vec(dashboard)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ETAG, etag)
        .body(Body::from(body))
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))
}

async fn cached_dashboard_response(
    ctx: &Arc<Context>,
    if_none_match: Option<&str>,
) -> Result<Option<Response>, (StatusCode, String)> {
    let now = Instant::now();
    let Some((generation, base_hash)) = cached_dashboard_identity(now, ctx).await else {
        return Ok(None);
    };
    let (embedded_note_count, embedding_note) = dashboard_embedding(ctx)
        .await
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    let etag = dashboard_etag(base_hash, embedded_note_count, embedding_note.as_ref());
    if if_none_match == Some(etag.as_str()) {
        return not_modified_dashboard_response(&etag).map(Some);
    }
    let Some(mut dashboard) = cached_dashboard_for_generation(now, generation, ctx).await else {
        return Ok(None);
    };
    apply_dashboard_embedding(&mut dashboard, embedded_note_count, embedding_note);
    dashboard_json_response(&dashboard, &etag).map(Some)
}

async fn refresh_dashboard_embedding_status(
    ctx: &Context,
    dashboard: &mut DashboardDto,
) -> anyhow::Result<()> {
    let status = embedding_dashboard_status(ctx).await?;
    dashboard.embedded_note_count = status.embedded_note_count;
    dashboard.embedding_note = status
        .processing_note
        .map(|note| DashboardEmbeddingNoteDto {
            id: note.id,
            title: note.title,
        });
    Ok(())
}

#[utoipa::path(
    get,
    path = "/api/dashboard",
    tag = "dashboard",
    responses(
        (status = 200, description = "Dashboard summary", body = DashboardDto),
        (status = 304, description = "Dashboard summary unchanged"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn dashboard_handler(
    State(ctx): State<Arc<Context>>,
    headers: HeaderMap,
) -> Result<Response, (axum::http::StatusCode, String)> {
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok());
    let context_id = Arc::as_ptr(&ctx) as usize;
    if let Some(response) = cached_dashboard_response(&ctx, if_none_match).await? {
        return Ok(response);
    }

    let _fill = dashboard_cache_fill().lock().await;
    if let Some(response) = cached_dashboard_response(&ctx, if_none_match).await? {
        return Ok(response);
    }

    let generation = dashboard_cache_generation();
    let value = load_dashboard(&ctx, generation, context_id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let etag = dashboard_etag(
        dashboard_base_hash(&value),
        value.embedded_note_count,
        value.embedding_note.as_ref(),
    );
    publish_dashboard_cache(generation, Arc::downgrade(&ctx), value.clone()).await;
    if if_none_match == Some(etag.as_str()) {
        return not_modified_dashboard_response(&etag);
    }
    dashboard_json_response(&value, &etag)
}

#[utoipa::path(
    post,
    path = "/api/notes",
    tag = "notes",
    request_body = SaveNoteRequestDocumentation,
    responses(
        (status = 200, description = "Note saved", body = SaveNoteResponse),
        (status = 400, description = "Invalid note or directory ID", content((String = "text/plain"), (DirectoryApiError = "application/json"))),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 409, description = "Duplicate note", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn save_note_handler(
    State(ctx): State<Arc<Context>>,
    req: Result<Json<SaveNoteRequest>, JsonRejection>,
) -> Result<Json<SaveNoteResponse>, Response> {
    let Json(req) =
        req.map_err(|_| (StatusCode::BAD_REQUEST, "invalid note request").into_response())?;
    let attachments =
        decode_attachment_requests(req.attachments).map_err(IntoResponse::into_response)?;
    let Located { note, location } = save_note_in_directory(
        &ctx,
        SaveNoteInput {
            title: req.title,
            content: req.content,
            attachments,
            labels: req.labels,
        },
        req.directory_id,
    )
    .await
    .map_err(|e| {
        if top_level_error::<DirectoryError>(&e).is_some() {
            return DirectoryApiError::from(e).into_response();
        }
        // Validation failures are the caller's fault (400); anything else (DB txn, insert,
        // enqueue) is an infra failure (500). save_note preserves the typed ValidationError
        // in the anyhow chain, so we downcast to tell them apart.
        let status = if e.downcast_ref::<note_core::DuplicateNoteError>().is_some() {
            axum::http::StatusCode::CONFLICT
        } else if e.downcast_ref::<note_core::ValidationError>().is_some()
            || e.downcast_ref::<note_core::LabelKeyValidationError>()
                .is_some()
        {
            axum::http::StatusCode::BAD_REQUEST
        } else {
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        };
        (status, e.to_string()).into_response()
    })?;
    invalidate_dashboard_cache();
    Ok(Json(SaveNoteResponse {
        id: note.id,
        directory_id: location.directory_id,
        placement_revision: location.placement_revision,
        placement_updated_at: location.placement_updated_at,
    }))
}

#[utoipa::path(
    post,
    path = "/api/notes/bulk-labels",
    tag = "notes",
    request_body = BulkUpdateNoteLabelsRequest,
    responses(
        (status = 200, description = "Bulk note label update result", body = BulkUpdateNoteLabelsResponse),
        (status = 400, description = "Invalid bulk label update", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn bulk_update_note_labels_handler(
    State(ctx): State<Arc<Context>>,
    req: Result<Json<BulkUpdateNoteLabelsRequest>, JsonRejection>,
) -> Result<Json<BulkUpdateNoteLabelsResponse>, (axum::http::StatusCode, String)> {
    let Json(req) = req.map_err(|_| {
        (
            axum::http::StatusCode::BAD_REQUEST,
            "invalid bulk note label update request".into(),
        )
    })?;
    let result = bulk_update_note_labels(
        &ctx,
        BulkUpdateNoteLabelsInput {
            selector: req.selector,
            set: req.set,
            remove: req.remove,
        },
    )
    .await
    .map_err(map_bulk_update_note_labels_error)?;
    Ok(Json(BulkUpdateNoteLabelsResponse {
        matched: result.matched,
        updated: result.updated,
        unchanged: result.unchanged,
    }))
}

#[utoipa::path(
    post,
    path = "/api/notes/batch-labels",
    tag = "notes",
    request_body = BatchUpdateNoteLabelsRequest,
    responses(
        (status = 200, description = "Selected-note label update result", body = BatchUpdateNoteLabelsResponse),
        (status = 400, description = "Invalid selected-note label update", body = NoteMutationApiError),
        (status = 404, description = "Note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn batch_update_note_labels_handler(
    State(ctx): State<Arc<Context>>,
    NoteJson(req): NoteJson<BatchUpdateNoteLabelsRequest>,
) -> Result<Json<BatchUpdateNoteLabelsResponse>, NoteMutationApiError> {
    let result = batch_update_note_labels(
        &ctx,
        BatchUpdateNoteLabelsInput {
            notes: req.notes.into_iter().map(BatchNoteTarget::from).collect(),
            action: req.action.into(),
        },
    )
    .await
    .map_err(NoteMutationApiError::from_anyhow)?;

    Ok(Json(BatchUpdateNoteLabelsResponse {
        requested: result.requested,
        updated: result.updated,
        unchanged: result.unchanged,
    }))
}

#[utoipa::path(
    post,
    path = "/api/notes/batch-delete",
    tag = "notes",
    request_body = BatchDeleteNotesRequest,
    responses(
        (status = 200, description = "Selected notes moved to Trash", body = BatchDeleteNotesResponse),
        (status = 400, description = "Invalid selected-note delete request", body = NoteMutationApiError),
        (status = 404, description = "Note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn batch_delete_notes_handler(
    State(ctx): State<Arc<Context>>,
    NoteJson(req): NoteJson<BatchDeleteNotesRequest>,
) -> Result<Json<BatchDeleteNotesResponse>, NoteMutationApiError> {
    let result = batch_delete_notes(
        &ctx,
        BatchDeleteNotesInput {
            notes: req.notes.into_iter().map(BatchNoteTarget::from).collect(),
        },
    )
    .await
    .map_err(NoteMutationApiError::from_anyhow)?;

    if result.deleted > 0 {
        ctx.notify_note_mutated();
    }

    Ok(Json(BatchDeleteNotesResponse {
        requested: result.requested,
        deleted: result.deleted,
    }))
}

fn map_bulk_update_note_labels_error(error: anyhow::Error) -> (axum::http::StatusCode, String) {
    let caller_message = error
        .downcast_ref::<BulkUpdateNoteLabelsValidationError>()
        .map(ToString::to_string)
        .or_else(|| {
            error
                .downcast_ref::<note_core::ValidationError>()
                .map(ToString::to_string)
        })
        .or_else(|| {
            error
                .downcast_ref::<note_core::LabelKeyValidationError>()
                .map(ToString::to_string)
        });
    if caller_message
        .as_ref()
        .is_some_and(|message| error.to_string() == *message)
    {
        return (axum::http::StatusCode::BAD_REQUEST, caller_message.unwrap());
    }
    (
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "bulk note label update failed".into(),
    )
}

fn decode_attachment_requests(
    attachments: Vec<AttachmentRequest>,
) -> Result<Vec<NoteAttachment>, (axum::http::StatusCode, String)> {
    attachments
        .into_iter()
        .map(|attachment| {
            let id = attachment.id.clone();
            attachment.try_into().map_err(|error| {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    format!("invalid attachment {id}: {error}"),
                )
            })
        })
        .collect()
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct ListNotesQuery {
    /// Maximum notes to return; omitted values are normalized to 10 and all values are clamped to 0..=1000.
    #[serde(default)]
    #[param(default = 10, minimum = 0, maximum = 1000)]
    pub limit: Option<i64>,
    /// Number of notes to skip; omitted and negative values are normalized to 0.
    #[serde(default)]
    #[param(default = 0, minimum = 0)]
    pub offset: Option<i64>,
    /// Label selector: `&`-separated terms are ANDed; bare-key presence is supported;
    /// operators are `=`, `!=`, `>`, `>=`, `<`, `<=`; case-insensitive operators are
    /// `^=` (starts-with), `$=` (ends-with), and `~=` (regex). Exact raw equality is
    /// `==` with `~<percent-encoded-key>==<percent-encoded-value>`; the reserved prefix
    /// preserves legacy selector meanings while reserved characters, empty values, and whitespace round-trip.
    #[serde(default)]
    pub label: Option<String>,
    /// Note scope. Omitting it selects all notes.
    #[param(schema_with = crate::openapi::directory_scope_schema)]
    pub scope: Option<String>,
    /// Required for scope=directory.
    pub directory_id: Option<String>,
    /// Include descendants when scope=directory. Defaults to false.
    #[param(schema_with = crate::openapi::recursive_directory_schema)]
    pub recursive: Option<String>,
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[allow(dead_code)]
struct CountNotesQuery {
    /// Label selector: `&`-separated terms are ANDed; bare-key presence is supported;
    /// operators are `=`, `!=`, `>`, `>=`, `<`, `<=`; case-insensitive operators are
    /// `^=` (starts-with), `$=` (ends-with), and `~=` (regex). Exact raw equality is
    /// `==` with `~<percent-encoded-key>==<percent-encoded-value>`; the reserved prefix
    /// preserves legacy selector meanings while reserved characters, empty values, and whitespace round-trip.
    #[serde(default)]
    label: Option<String>,
    /// Accepted and validated for compatibility; values do not affect the count.
    #[serde(default)]
    limit: Option<i64>,
    /// Accepted and validated for compatibility; values do not affect the count.
    #[serde(default)]
    offset: Option<i64>,
    /// Note scope. Omitting it selects all notes.
    #[param(schema_with = crate::openapi::directory_scope_schema)]
    scope: Option<String>,
    /// Required for scope=directory.
    directory_id: Option<String>,
    /// Include descendants when scope=directory. Defaults to false.
    #[param(schema_with = crate::openapi::recursive_directory_schema)]
    recursive: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/notes",
    tag = "notes",
    params(ListNotesQuery),
    responses(
        (status = 200, description = "Notes", body = Vec<NoteListDto>),
        (status = 400, description = "Invalid label selector or scope", content((String = "text/plain"), (DirectoryApiError = "application/json"))),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn list_notes_handler(
    State(ctx): State<Arc<Context>>,
    query: Result<Query<ListNotesQuery>, QueryRejection>,
) -> Result<Json<Vec<NoteListDto>>, Response> {
    let Query(req) = query.map_err(IntoResponse::into_response)?;
    let scope = parse_note_query_scope(
        req.scope.as_deref(),
        req.directory_id,
        req.recursive.as_deref(),
    )?;
    let notes = list_located_note_summaries(
        &ctx,
        ListNotesParams {
            limit: Some(normalized_list_limit(req.limit)),
            offset: Some(normalized_list_offset(req.offset)),
            label: req.label,
        },
        scope,
    )
    .await
    .map_err(map_note_read_error)?;
    Ok(Json(notes.into_iter().map(Into::into).collect()))
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct CountNotesResponse {
    pub total: usize,
}

#[utoipa::path(
    get,
    path = "/api/notes/count",
    tag = "notes",
    params(CountNotesQuery),
    responses(
        (status = 200, description = "Note count", body = CountNotesResponse),
        (status = 400, description = "Invalid compatibility query value or scope", content((String = "text/plain"), (DirectoryApiError = "application/json"))),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn count_notes_handler(
    State(ctx): State<Arc<Context>>,
    query: Result<Query<CountNotesQuery>, QueryRejection>,
) -> Result<Json<CountNotesResponse>, Response> {
    let Query(req) = query.map_err(IntoResponse::into_response)?;
    let scope = parse_note_query_scope(
        req.scope.as_deref(),
        req.directory_id,
        req.recursive.as_deref(),
    )?;
    let total = count_notes_scoped(&ctx, req.label, scope)
        .await
        .map_err(map_note_read_error)?;
    Ok(Json(CountNotesResponse { total }))
}

#[utoipa::path(
    get,
    path = "/api/notes/{id}",
    tag = "notes",
    params(("id" = String, Path, description = "Note ID")),
    responses(
        (status = 200, description = "Note", body = NoteDto),
        (status = 404, description = "Note not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn get_note_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
) -> Result<Json<NoteDto>, (axum::http::StatusCode, String)> {
    match get_located_note(&ctx, &id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    {
        Some((Located { note, location }, breadcrumbs)) => Ok(Json(NoteDto {
            directory_id: Some(location.directory_id),
            placement_revision: Some(location.placement_revision),
            placement_updated_at: location.placement_updated_at,
            breadcrumbs: Some(breadcrumbs.into_iter().map(Into::into).collect()),
            ..note.into()
        })),
        None => Err((axum::http::StatusCode::NOT_FOUND, "note not found".into())),
    }
}

#[utoipa::path(
    get,
    path = "/api/notes/{id}/raw",
    tag = "notes",
    params(
        ("id" = String, Path, description = "Note ID"),
        NoteContentQuery
    ),
    responses(
        (status = 200, description = "Raw Markdown or rendered HTML", content(
            (String = "text/markdown"),
            (String = "text/html")
        )),
        (status = 400, description = "Unsupported content type", body = String, content_type = "text/plain"),
        (status = 404, description = "Note not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn get_note_raw_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    Query(query): Query<NoteContentQuery>,
) -> Result<Response, (axum::http::StatusCode, String)> {
    let content = get_note_markdown(&ctx, &id)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| {
            (
                axum::http::StatusCode::NOT_FOUND,
                "note not found".to_string(),
            )
        })?;

    match query.output_type.as_deref() {
        None => markdown_response(content),
        Some("html") => {
            let attachment_base = format!("/api/notes/{id}/attachments");
            let mut content_html = yew_duskmoon::render_markdown_to_html_with_options(
                &content,
                yew_duskmoon::DmMarkdownOptions {
                    base_url: Some(attachment_base.clone()),
                    ..yew_duskmoon::DmMarkdownOptions::default()
                },
            );
            content_html = rewrite_relative_attachment_urls(&content_html, &attachment_base);
            let document = crate::render::render_embedded_markdown_document(&content_html);
            Response::builder()
                .header(
                    axum::http::header::CONTENT_TYPE,
                    "text/html; charset=utf-8",
                )
                .header("x-content-type-options", "nosniff")
                .header(
                    "content-security-policy",
                    "default-src 'none'; img-src 'self' data: https:; style-src 'unsafe-inline'; frame-ancestors *; base-uri 'none'; form-action 'none'",
                )
                .body(Body::from(document))
                .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        Some(output_type) => Err((
            axum::http::StatusCode::BAD_REQUEST,
            format!("unsupported content type: {output_type}"),
        )),
    }
}

#[derive(Deserialize, Default, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct NoteContentQuery {
    #[serde(rename = "type")]
    #[param(
        rename = "type",
        schema_with = crate::openapi::note_content_type_schema
    )]
    output_type: Option<String>,
}

#[utoipa::path(
    get,
    path = "/notes/{id}/content",
    tag = "notes",
    params(
        ("id" = String, Path, description = "Note ID"),
        NoteContentQuery
    ),
    responses(
        (status = 200, description = "Raw Markdown or rendered HTML", content(
            (String = "text/markdown"),
            (String = "text/html")
        )),
        (status = 400, description = "Unsupported content type", body = String, content_type = "text/plain"),
        (status = 404, description = "Note not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn get_note_content_handler(
    state: State<Arc<Context>>,
    path: Path<String>,
    query: Query<NoteContentQuery>,
) -> Result<Response, (axum::http::StatusCode, String)> {
    get_note_raw_handler(state, path, query).await
}

fn markdown_response(content: String) -> Result<Response, (axum::http::StatusCode, String)> {
    Response::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            "text/markdown; charset=utf-8",
        )
        .header("x-content-type-options", "nosniff")
        .body(Body::from(content))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[utoipa::path(
    get,
    path = "/api/notes/{id}/attachments/{path}",
    tag = "notes",
    params(
        ("id" = String, Path, description = "Note ID"),
        ("path" = String, Path, description = "Attachment path")
    ),
    responses(
        (status = 200, description = "Attachment bytes using the stored MIME type", body = inline(crate::openapi::Binary), content_type = "*/*"),
        (status = 404, description = "Attachment not found", body = String, content_type = "text/plain"),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn get_attachment_handler(
    State(ctx): State<Arc<Context>>,
    Path((id, path)): Path<(String, String)>,
) -> Result<Response, (axum::http::StatusCode, String)> {
    let attachment = get_note_attachment(&ctx, &id, &path)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .ok_or_else(|| {
            (
                axum::http::StatusCode::NOT_FOUND,
                "attachment not found".to_string(),
            )
        })?;

    Response::builder()
        .header(axum::http::header::CONTENT_TYPE, attachment.mime)
        .header("x-content-type-options", "nosniff")
        .body(Body::from(attachment.content))
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

#[utoipa::path(
    put,
    path = "/api/notes/{id}",
    tag = "notes",
    params(("id" = String, Path, description = "Note ID")),
    request_body = UpdateNoteRequestDocumentation,
    responses(
        (status = 200, description = "Updated note", body = NoteDto),
        (status = 400, description = "Invalid note or missing expected revision", body = NoteMutationApiError),
        (status = 404, description = "Note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn update_note_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    NoteJson(req): NoteJson<UpdateNoteRequest>,
) -> Result<Json<NoteDto>, NoteMutationApiError> {
    let attachments = decode_attachment_requests(req.attachments)
        .map_err(|(_, message)| NoteMutationApiError::invalid_input(message))?;
    let note = update_note(
        &ctx,
        &id,
        req.expected_revision,
        SaveNoteInput {
            title: req.title,
            content: req.content,
            attachments,
            labels: req.labels,
        },
    )
    .await
    .map_err(NoteMutationApiError::from_anyhow)?;

    match note {
        Some(note) => {
            invalidate_dashboard_cache();
            Ok(Json(NoteDto::from(note)))
        }
        None => Err(NoteMutationApiError::not_found(id)),
    }
}

#[utoipa::path(
    delete,
    path = "/api/notes/{id}",
    tag = "notes",
    params(("id" = String, Path, description = "Note ID"), ExpectedRevisionQuery),
    responses(
        (status = 204, description = "Note moved to Trash"),
        (status = 400, description = "Missing expected revision", body = NoteMutationApiError),
        (status = 404, description = "Note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn delete_note_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    NoteQuery(query): NoteQuery<ExpectedRevisionQuery>,
) -> Result<axum::http::StatusCode, NoteMutationApiError> {
    match delete_note(&ctx, &id, query.expected_revision)
        .await
        .map_err(NoteMutationApiError::from_anyhow)?
    {
        true => {
            invalidate_dashboard_cache();
            Ok(axum::http::StatusCode::NO_CONTENT)
        }
        false => Err(NoteMutationApiError::not_found(id)),
    }
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
struct TrashScopeQuery {
    /// Note scope. Omitting it selects trash across all directories.
    #[param(schema_with = crate::openapi::directory_scope_schema)]
    scope: Option<String>,
    /// Required for scope=directory.
    directory_id: Option<String>,
    /// Include descendants when scope=directory. Defaults to false.
    #[param(schema_with = crate::openapi::recursive_directory_schema)]
    recursive: Option<String>,
}

#[utoipa::path(
    get,
    path = "/api/trash",
    tag = "trash",
    params(TrashScopeQuery),
    responses(
        (status = 200, description = "Trashed notes", body = Vec<TrashNoteDto>),
        (status = 400, description = "Invalid scope", body = DirectoryApiError),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn list_deleted_notes_handler(
    State(ctx): State<Arc<Context>>,
    query: Result<Query<TrashScopeQuery>, QueryRejection>,
) -> Result<Json<Vec<TrashNoteDto>>, Response> {
    let Query(req) = query.map_err(IntoResponse::into_response)?;
    let scope = parse_note_query_scope(
        req.scope.as_deref(),
        req.directory_id,
        req.recursive.as_deref(),
    )?;
    let notes = list_located_deleted_note_summaries_scoped(&ctx, scope)
        .await
        .map_err(map_note_read_error)?;
    Ok(Json(notes.into_iter().map(TrashNoteDto::from).collect()))
}

#[derive(Deserialize, utoipa::ToSchema)]
struct RestoreNotesRequest {
    #[schema(min_items = 1)]
    notes: Vec<RestoreNoteInputRequest>,
}

#[derive(Deserialize, utoipa::ToSchema)]
struct RestoreNoteInputRequest {
    id: String,
    expected_revision: i64,
}

#[utoipa::path(
    post,
    path = "/api/trash/restore",
    tag = "trash",
    request_body = RestoreNotesRequest,
    responses(
        (status = 204, description = "Notes restored"),
        (status = 400, description = "Invalid restore request", body = NoteMutationApiError),
        (status = 404, description = "Trashed note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn restore_notes_handler(
    State(ctx): State<Arc<Context>>,
    NoteJson(req): NoteJson<RestoreNotesRequest>,
) -> Result<axum::http::StatusCode, NoteMutationApiError> {
    if req.notes.is_empty() {
        return Err(NoteMutationApiError::invalid_input(
            "at least one note id is required",
        ));
    }
    let entries = req
        .notes
        .into_iter()
        .map(|note| RestoreNoteInput {
            id: note.id,
            expected_revision: note.expected_revision,
        })
        .collect::<Vec<_>>();
    match restore_notes(&ctx, &entries)
        .await
        .map_err(NoteMutationApiError::from_anyhow)?
    {
        true => {
            invalidate_dashboard_cache();
            Ok(axum::http::StatusCode::NO_CONTENT)
        }
        false => Err(NoteMutationApiError::invalid_input(
            "at least one note id is required",
        )),
    }
}

#[utoipa::path(
    delete,
    path = "/api/trash/{id}",
    tag = "trash",
    params(("id" = String, Path, description = "Note ID"), ExpectedRevisionQuery),
    responses(
        (status = 204, description = "Note permanently deleted"),
        (status = 400, description = "Missing expected revision", body = NoteMutationApiError),
        (status = 404, description = "Trashed note not found", body = NoteMutationApiError),
        (status = 409, description = "Stale note revision", body = NoteMutationApiError),
        (status = 500, description = "Server error", body = NoteMutationApiError)
    )
)]
async fn permanently_delete_note_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    NoteQuery(query): NoteQuery<ExpectedRevisionQuery>,
) -> Result<axum::http::StatusCode, NoteMutationApiError> {
    match permanently_delete_note(&ctx, &id, query.expected_revision)
        .await
        .map_err(NoteMutationApiError::from_anyhow)?
    {
        true => Ok(axum::http::StatusCode::NO_CONTENT),
        false => Err(NoteMutationApiError::not_found(id)),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SearchQuery {
    pub query: String,
    pub limit: usize,
    /// Label selector: `&`-separated terms are ANDed; bare-key presence is supported;
    /// operators are `=`, `!=`, `>`, `>=`, `<`, `<=`; case-insensitive operators are
    /// `^=` (starts-with), `$=` (ends-with), and `~=` (regex). Exact raw equality is
    /// `==` with `~<percent-encoded-key>==<percent-encoded-value>`; the reserved prefix
    /// preserves legacy selector meanings while reserved characters, empty values, and whitespace round-trip.
    #[serde(default)]
    pub label: Option<String>,
    /// Note scope. Omitting it selects all notes.
    #[schema(schema_with = crate::openapi::directory_scope_schema)]
    pub scope: Option<String>,
    /// Required for scope=directory.
    pub directory_id: Option<String>,
    /// Include descendants when scope=directory. Defaults to false.
    pub recursive: Option<bool>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct SearchResultDto {
    pub id: String,
    pub title: String,
    #[schema(schema_with = crate::openapi::label_pairs_schema)]
    pub labels: Vec<(String, String)>,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: i64,
    pub score: f32, // fused RRF score — label as such in any client UI, not "similarity" (docs/design.md §7)
    pub directory_id: String,
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

#[utoipa::path(
    post,
    path = "/api/notes/search",
    tag = "notes",
    request_body = SearchQuery,
    responses(
        (status = 200, description = "Search results", body = Vec<SearchResultDto>),
        (status = 400, description = "Invalid label selector or scope", content((String = "text/plain"), (DirectoryApiError = "application/json"))),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = String, content_type = "text/plain")
    )
)]
async fn search_handler(
    State(ctx): State<Arc<Context>>,
    request: Result<Json<SearchQuery>, JsonRejection>,
) -> Result<Json<Vec<SearchResultDto>>, Response> {
    let Json(req) = request.map_err(|error| match error {
        JsonRejection::JsonDataError(_) => {
            DirectoryApiError::invalid_request("Invalid note search parameters").into_response()
        }
        _ => error.into_response(),
    })?;
    let scope = parse_note_scope(req.scope.as_deref(), req.directory_id, req.recursive)?;
    let results = search_notes_scoped(&ctx, &req.query, req.limit, req.label, scope)
        .await
        .map_err(map_note_read_error)?;
    Ok(Json(
        results
            .into_iter()
            .map(|Located { note: r, location }| SearchResultDto {
                id: r.note.id,
                title: r.note.title,
                labels: r
                    .note
                    .labels
                    .iter()
                    .map(|label| (label.key.clone(), label.value.clone()))
                    .collect(),
                created_at: r.note.created_at,
                updated_at: r.note.updated_at,
                revision: r.note.revision,
                score: r.score,
                directory_id: location.directory_id,
                placement_revision: location.placement_revision,
                placement_updated_at: location.placement_updated_at,
            })
            .collect(),
    ))
}

fn parse_note_scope(
    scope: Option<&str>,
    directory_id: Option<String>,
    recursive: Option<bool>,
) -> Result<DirectoryScope, Response> {
    parse_directory_scope(scope, directory_id, recursive)
        .map_err(|error| DirectoryApiError::from(&error).into_response())
}

fn parse_note_query_scope(
    scope: Option<&str>,
    directory_id: Option<String>,
    recursive: Option<&str>,
) -> Result<DirectoryScope, Response> {
    let recursive = recursive.map(str::parse).transpose().map_err(|_| {
        DirectoryApiError::invalid_request("recursive must be true or false").into_response()
    })?;
    parse_note_scope(scope, directory_id, recursive)
}

fn map_note_read_error(error: anyhow::Error) -> Response {
    if top_level_error::<DirectoryError>(&error).is_some() {
        return DirectoryApiError::from(error).into_response();
    }
    let status = if error
        .downcast_ref::<note_core::LabelSelectorParseError>()
        .is_some()
    {
        axum::http::StatusCode::BAD_REQUEST
    } else {
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, error.to_string()).into_response()
}

#[utoipa::path(
    post,
    path = "/api/render",
    tag = "rendering",
    request_body = RenderRequest,
    responses(
        (status = 200, description = "Rendered HTML", body = String, content_type = "text/html")
    )
)]
async fn render_handler(Json(req): Json<RenderRequest>) -> Html<String> {
    let mut html = crate::render::render_markdown_html(&req.content);
    if let Some(base) = req.attachment_base {
        html = rewrite_relative_attachment_urls(&html, &base);
    }
    Html(html)
}

fn rewrite_relative_attachment_urls(html: &str, base: &str) -> String {
    let base = base.trim_end_matches('/');
    html.replace("href=\"./", &format!("href=\"{base}/"))
        .replace("src=\"./", &format!("src=\"{base}/"))
}

pub fn notes_router<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Arc<Context>: FromRef<S>,
{
    #[derive(OpenApi)]
    #[openapi(paths(get_attachment_handler))]
    struct AttachmentOpenApi;

    OpenApiRouter::with_openapi(AttachmentOpenApi::openapi())
        .routes(routes!(save_note_handler, list_notes_handler))
        .routes(routes!(bulk_update_note_labels_handler))
        .routes(routes!(batch_update_note_labels_handler))
        .routes(routes!(batch_delete_notes_handler))
        .routes(routes!(count_notes_handler))
        .routes(routes!(list_deleted_notes_handler))
        .routes(routes!(restore_notes_handler))
        .routes(routes!(permanently_delete_note_handler))
        .routes(routes!(dashboard_handler))
        .routes(routes!(
            get_note_handler,
            update_note_handler,
            delete_note_handler
        ))
        .routes(routes!(get_note_raw_handler))
        .routes(routes!(get_note_content_handler))
        .route(
            "/api/notes/{id}/attachments/{*path}",
            route_get(get_attachment_handler),
        )
        // POST (not GET) because search takes a JSON body: browsers' Fetch API forbids a body on
        // GET, so the Wasm frontend (gloo-net) can't call a GET-with-body search. POST-with-body is
        // the standard pattern for structured search params.
        .routes(routes!(search_handler))
        .routes(routes!(render_handler))
        .merge(crate::directories_api::router::<S>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Request, StatusCode};
    use axum::{body::Body, Router};
    use http_body_util::BodyExt;
    use note_attachments::{AttachmentStore, AttachmentStoreInfo, FilesystemAttachmentStore};
    use note_embedding::StubEmbedder;
    use note_storage::{
        ActiveNoteSource, AttachmentMetadataUpdate, AttachmentOperation,
        AttachmentOperationRepository, AttachmentOperationStatus, BackendInfo,
        EmbeddingDashboardStatus, EmbeddingJob, EmbeddingRepository, LabelRepository,
        NewAttachmentOperation, NewNote, NoteChunk, NoteFieldsUpdate, NoteMutationResult,
        NoteUpdate, NotesRepository, OrgRepository, RetrievalRepository, SettingsRepository,
        StorageBackend, StorageError, StorageErrorKind, StorageResult, StorageSession,
        StorageTransaction, TransactionMode, UpsertNoteChunk,
    };
    use note_storage_turso::TursoStorage;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    static BULK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    struct RecordingReadAttachmentStore {
        inner: FilesystemAttachmentStore,
        read_calls: AtomicUsize,
    }

    struct FailingBeginStorageBackend {
        inner: Arc<dyn StorageBackend>,
    }

    struct RollbackFailingStorageBackend {
        inner: Arc<dyn StorageBackend>,
    }

    struct RollbackFailingTransaction {
        inner: Box<dyn StorageTransaction>,
    }

    #[async_trait::async_trait]
    impl StorageBackend for FailingBeginStorageBackend {
        async fn session(&self) -> StorageResult<Box<dyn StorageSession>> {
            self.inner.session().await
        }

        async fn begin(
            &self,
            _mode: TransactionMode,
        ) -> StorageResult<Box<dyn StorageTransaction>> {
            Err(StorageError::new(
                StorageErrorKind::Unavailable,
                "private repository failure detail",
            ))
        }

        async fn info(&self) -> StorageResult<BackendInfo> {
            self.inner.info().await
        }
    }

    #[async_trait::async_trait]
    impl StorageBackend for RollbackFailingStorageBackend {
        async fn session(&self) -> StorageResult<Box<dyn StorageSession>> {
            self.inner.session().await
        }

        async fn begin(&self, mode: TransactionMode) -> StorageResult<Box<dyn StorageTransaction>> {
            Ok(Box::new(RollbackFailingTransaction {
                inner: self.inner.begin(mode).await?,
            }))
        }

        async fn info(&self) -> StorageResult<BackendInfo> {
            self.inner.info().await
        }
    }

    macro_rules! impl_forward_repository {
        ($repository:path { $(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)* }) => {
            #[async_trait::async_trait]
            impl $repository for RollbackFailingTransaction {
                $(
                    async fn $name(&self, $($arg: $ty),*) -> StorageResult<$result> {
                        self.inner.$name($($arg),*).await
                    }
                )*
            }
        };
    }

    impl_forward_repository! {
        NotesRepository {
            fn insert_note(note: NewNote<'_>) -> ();
            fn get_note_revision(id: &str) -> Option<i64>;
            fn note_exists(id: &str) -> bool;
            fn get_note(id: &str) -> Option<note_core::Note>;
            fn get_note_content(id: &str) -> Option<String>;
            fn update_note(note: NoteUpdate<'_>) -> NoteMutationResult<()>;
            fn update_note_fields(note: NoteFieldsUpdate<'_>) -> NoteMutationResult<()>;
            fn update_note_attachments(note: AttachmentMetadataUpdate<'_>) -> NoteMutationResult<()>;
            fn soft_delete_note(id: &str, expected_revision: i64, deleted_at: i64) -> NoteMutationResult<()>;
            fn get_deleted_note_content_and_revision(id: &str) -> Option<(String, i64)>;
            fn get_deleted_note_snapshot(id: &str) -> Option<note_storage::DeletedNoteSnapshot>;
            fn restore_note(id: &str, expected_revision: i64) -> NoteMutationResult<()>;
            fn permanently_delete_note(id: &str, expected_revision: i64) -> NoteMutationResult<()>;
            fn list_expired_deleted_note_ids(cutoff: i64) -> Vec<String>;
            fn clear_note_search_data(id: &str) -> ();
            fn clear_note_labels(id: &str) -> ();
            fn clear_note_chunk_derived(id: &str, chunk_idx: i64) -> ();
            fn clear_note_chunks_from_derived(id: &str, min_chunk_idx: i64) -> ();
            fn list_notes(
                selectors: &[note_core::LabelSelector],
                limit: Option<i64>,
                offset: Option<i64>,
            ) -> Vec<note_core::Note>;
            fn list_all_notes() -> Vec<note_core::Note>;
            fn list_note_summaries(
                selectors: &[note_core::LabelSelector],
                limit: Option<i64>,
                offset: Option<i64>,
            ) -> Vec<note_core::NoteListItem>;
            fn list_deleted_note_summaries() -> Vec<note_core::NoteListItem>;
            fn count_notes(selectors: &[note_core::LabelSelector]) -> usize;
            fn matching_note_ids(selectors: &[note_core::LabelSelector]) -> Vec<String>;
            fn matching_note_ids_for_update(selectors: &[note_core::LabelSelector]) -> Vec<String>;
            fn active_note_revisions_for_update(ids: &[String]) -> Vec<(String, i64)>;
            fn advance_note_updated_at(id: &str, now: i64) -> u64;
            fn list_active_note_sources() -> Vec<ActiveNoteSource>;
        }
    }

    impl_forward_repository! {
        AttachmentOperationRepository {
            fn insert_attachment_operation(operation: NewAttachmentOperation) -> AttachmentOperation;
            fn get_attachment_operation(id: &str) -> Option<AttachmentOperation>;
            fn list_attachment_operations_for_note(note_id: &str) -> Vec<AttachmentOperation>;
            fn claim_attachment_operations(
                owner: &str,
                now: i64,
                lease_expires_at: i64,
                limit: i64,
            ) -> Vec<AttachmentOperation>;
            fn complete_attachment_operation(
                id: &str,
                owner: &str,
                expected_attempt: i64,
                updated_at: i64,
            ) -> bool;
            fn fail_attachment_operation(
                id: &str,
                owner: &str,
                expected_attempt: i64,
                status: AttachmentOperationStatus,
                next_attempt_at: Option<i64>,
                last_error: &str,
                updated_at: i64,
            ) -> bool;
        }
    }

    impl_forward_repository! {
        LabelRepository {
            fn insert_label_key(key: &str, description: &str) -> ();
            fn insert_label_key_if_missing(key: &str, description: &str) -> ();
            fn insert_label_key_with_type(
                key: &str,
                description: &str,
                value_type: note_core::LabelValueType,
            ) -> ();
            fn list_label_keys() -> Vec<note_core::LabelKey>;
            fn update_label_key(key: &str, description: &str) -> ();
            fn update_label_key_with_type(
                key: &str,
                description: &str,
                value_type: note_core::LabelValueType,
            ) -> ();
            fn delete_label_key(key: &str) -> ();
            fn delete_unused_label_keys(protected_keys: &[String]) -> u64;
            fn attach_label(note_id: &str, key: &str, value: &str) -> ();
            fn set_note_label(note_id: &str, key: &str, value: &str) -> bool;
            fn remove_note_label(note_id: &str, key: &str) -> bool;
            fn labels_for_note(note_id: &str) -> Vec<note_core::Label>;
            fn label_note_counts() -> Vec<(String, usize)>;
            fn label_value_counts(keys: &[String]) -> Vec<note_storage::LabelValueCount>;
            fn find_note_with_labels(labels: &[(String, String)]) -> Option<String>;
        }
    }

    impl_forward_repository! {
        EmbeddingRepository {
            fn embedding_dashboard_status() -> EmbeddingDashboardStatus;
            fn list_note_chunks(note_id: &str) -> Vec<NoteChunk>;
            fn get_note_chunk(note_id: &str, chunk_idx: i64) -> Option<NoteChunk>;
            fn upsert_note_chunk(chunk: UpsertNoteChunk<'_>) -> ();
            fn mark_note_chunk_status(
                note_id: &str,
                chunk_idx: i64,
                content_hash: &str,
                note_revision: i64,
                status: &str,
                updated_at: i64,
            ) -> u64;
            fn delete_note_chunks_from(note_id: &str, min_chunk_idx: i64) -> u64;
            fn chunk_embedding_exists(note_id: &str, chunk_idx: i64) -> bool;
            fn enqueue_embedding_job(
                note_id: &str,
                chunk_idx: i64,
                content_hash: &str,
                content: &str,
                note_revision: i64,
                now: i64,
            ) -> ();
            fn delete_stale_embedding_jobs_for_chunk(
                note_id: &str,
                chunk_idx: i64,
                current_hash: &str,
            ) -> u64;
            fn delete_embedding_jobs_from_chunk(note_id: &str, min_chunk_idx: i64) -> u64;
            fn claim_pending_embedding_jobs(limit: usize, now: i64) -> Vec<EmbeddingJob>;
            fn delete_embedding_job(id: i64) -> u64;
            fn fail_embedding_job(
                id: i64,
                attempts: i64,
                max_attempts: i64,
                error: &str,
                now: i64,
            ) -> u64;
            fn requeue_processing_embedding_jobs(now: i64) -> u64;
            fn reset_embeddings_for_regeneration(now: i64) -> u64;
        }
    }

    impl_forward_repository! {
        RetrievalRepository {
            fn insert_chunk_embedding(note_id: &str, chunk_idx: i64, embedding: &[f32]) -> ();
            fn dense_search(
                query: &[f32],
                limit: usize,
                allowed_note_ids: Option<&[String]>,
            ) -> Vec<String>;
            fn title_search(
                query: &str,
                limit: usize,
                allowed_note_ids: Option<&[String]>,
            ) -> Vec<String>;
        }
    }

    impl_forward_repository! {
        SettingsRepository {
            fn get_system_config() -> note_core::SystemConfig;
            fn set_system_config(config: &note_core::SystemConfig) -> ();
            fn get_embedding_fingerprint() -> Option<String>;
            fn set_embedding_fingerprint(fingerprint: &str) -> ();
        }
    }

    impl OrgRepository for RollbackFailingTransaction {}

    #[async_trait::async_trait]
    impl StorageTransaction for RollbackFailingTransaction {
        async fn commit(self: Box<Self>) -> StorageResult<()> {
            self.inner.commit().await
        }

        async fn rollback(self: Box<Self>) -> StorageResult<()> {
            self.inner.rollback().await?;
            Err(StorageError::new(
                StorageErrorKind::Transaction,
                "ROLLBACK-SECRET-42",
            ))
        }
    }

    impl RecordingReadAttachmentStore {
        fn new(root: impl Into<std::path::PathBuf>) -> Self {
            Self {
                inner: FilesystemAttachmentStore::new(root.into()),
                read_calls: AtomicUsize::new(0),
            }
        }

        fn read_calls(&self) -> usize {
            self.read_calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl AttachmentStore for RecordingReadAttachmentStore {
        async fn put_immutable(
            &self,
            request: note_attachments::PutObjectRequest,
        ) -> anyhow::Result<note_attachments::StoredObject> {
            self.inner.put_immutable(request).await
        }

        async fn read_object(&self, object_key: &str) -> anyhow::Result<Vec<u8>> {
            self.inner.read_object(object_key).await
        }

        async fn head_object(
            &self,
            object_key: &str,
        ) -> anyhow::Result<note_attachments::ObjectMetadata> {
            self.inner.head_object(object_key).await
        }

        async fn delete_object(
            &self,
            object_key: &str,
        ) -> anyhow::Result<note_attachments::DeleteObjectOutcome> {
            self.inner.delete_object(object_key).await
        }

        async fn delete_legacy(
            &self,
            note_id: &str,
            path: &str,
        ) -> anyhow::Result<note_attachments::DeleteObjectOutcome> {
            self.inner.delete_legacy(note_id, path).await
        }

        async fn read_legacy(&self, note_id: &str, path: &str) -> anyhow::Result<Vec<u8>> {
            self.read_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.read_legacy(note_id, path).await
        }

        fn info(&self) -> AttachmentStoreInfo {
            self.inner.info()
        }
    }

    fn note_openapi_document() -> Value {
        let (_, openapi) = notes_router::<Arc<Context>>().split_for_parts();
        serde_json::to_value(openapi).unwrap()
    }

    #[tokio::test]
    async fn virtual_directory_routes_preserve_note_content_and_report_stale_moves() {
        let (app, _ctx, _dir) = test_app().await;
        let response = app
            .clone()
            .oneshot(post("/api/directories", r#"{"name":"Research"}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let directory: Value = serde_json::from_slice(&body).unwrap();
        let directory_id = directory["id"].as_str().unwrap();
        let response = app
            .clone()
            .oneshot(post(
                "/api/notes",
                &serde_json::json!({"title": "Document", "content": "Body", "directory_id": directory_id}).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let note: Value = serde_json::from_slice(&body).unwrap();
        let note_id = note["id"].as_str().unwrap();
        assert_eq!(note["placement_revision"], 1);

        let response = app
            .clone()
            .oneshot(get(&format!("/api/directories/{directory_id}")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let overview: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(overview["active_note_count"], 1);
        assert_eq!(overview["notes"][0]["id"], note_id);
        assert!(overview["notes"][0].get("content").is_none());
        let root = overview["root_directory_id"].as_str().unwrap();

        for expected_revision in [1, 0] {
            let response = app
                .clone()
                .oneshot(post(
                    "/api/notes/move",
                    &serde_json::json!({"directory_id": root, "entries": [{"note_id": note_id, "expected_placement_revision": expected_revision}]}).to_string(),
                ))
                .await
                .unwrap();
            let status = response.status();
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let result: Value = serde_json::from_slice(&body).unwrap();
            if expected_revision == 1 {
                assert_eq!(status, StatusCode::OK);
                assert_eq!(result["entries"][0]["placement_revision"], 2);
            } else {
                assert_eq!(status, StatusCode::CONFLICT);
                assert_eq!(result["code"], "stale_placement_revision");
            }
        }

        let response = app
            .clone()
            .oneshot(get(&format!("/api/notes/{note_id}")))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let detail: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(detail["directory_id"], root);
        assert_eq!(detail["content"], "Body");
        assert_eq!(detail["revision"], 1);

        let response = app
            .oneshot(get("/api/notes/count?scope=unfiled&recursive=false"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["code"], "invalid_directory_request");
    }

    fn operation_parameter<'a>(operation: &'a Value, name: &str) -> &'a Value {
        operation["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|parameter| parameter["name"] == name)
            .unwrap_or_else(|| panic!("missing parameter {name}"))
    }

    #[test]
    fn openapi_contains_all_note_operations() {
        let document = note_openapi_document();

        for (path, methods) in [
            ("/api/notes", &["get", "post"][..]),
            ("/api/directories", &["get", "post"][..]),
            ("/api/directories/{id}", &["get", "patch", "delete"][..]),
            ("/api/notes/move", &["post"][..]),
            ("/api/notes/bulk-labels", &["post"][..]),
            ("/api/notes/batch-labels", &["post"][..]),
            ("/api/notes/batch-delete", &["post"][..]),
            ("/api/notes/count", &["get"][..]),
            ("/api/notes/{id}", &["get", "put", "delete"][..]),
            ("/api/notes/{id}/raw", &["get"][..]),
            ("/notes/{id}/content", &["get"][..]),
            ("/api/notes/{id}/attachments/{path}", &["get"][..]),
            ("/api/notes/search", &["post"][..]),
            ("/api/render", &["post"][..]),
            ("/api/trash", &["get"][..]),
            ("/api/trash/restore", &["post"][..]),
            ("/api/trash/{id}", &["delete"][..]),
            ("/api/dashboard", &["get"][..]),
        ] {
            for method in methods {
                assert!(
                    document["paths"][path][method].is_object(),
                    "missing {method} {path}"
                );
            }
        }

        let raw_content =
            &document["paths"]["/api/notes/{id}/raw"]["get"]["responses"]["200"]["content"];
        assert_eq!(raw_content["text/markdown"]["schema"]["type"], "string");
        assert_eq!(raw_content["text/html"]["schema"]["type"], "string");

        let render_content =
            &document["paths"]["/api/render"]["post"]["responses"]["200"]["content"];
        assert_eq!(render_content["text/html"]["schema"]["type"], "string");

        let attachment_content = &document["paths"]["/api/notes/{id}/attachments/{path}"]["get"]
            ["responses"]["200"]["content"];
        assert_eq!(attachment_content["*/*"]["schema"]["type"], "string");
        assert_eq!(attachment_content["*/*"]["schema"]["format"], "binary");

        let plain_error =
            &document["paths"]["/api/notes"]["post"]["responses"]["400"]["content"]["text/plain"];
        assert_eq!(plain_error["schema"]["type"], "string");

        let empty_response = &document["paths"]["/api/notes/{id}"]["delete"]["responses"]["204"];
        assert!(
            empty_response.get("content").is_none(),
            "204 response must not publish a body"
        );
    }

    #[test]
    fn openapi_documents_exact_bulk_label_contract() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];
        let request = &schemas["BulkUpdateNoteLabelsRequest"];
        let response = &schemas["BulkUpdateNoteLabelsResponse"];

        let mut request_properties = request["properties"]
            .as_object()
            .expect("bulk request properties")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        request_properties.sort_unstable();
        assert_eq!(request_properties, vec!["remove", "selector", "set"]);
        assert_eq!(request["additionalProperties"], false);
        assert_eq!(request["required"], serde_json::json!(["selector"]));
        assert_eq!(request["properties"]["selector"]["type"], "string");
        assert_eq!(request["properties"]["selector"]["minLength"], 1);

        let set = &request["properties"]["set"];
        assert_eq!(set["type"], "array");
        assert_eq!(set["default"], serde_json::json!([]));
        assert!(set.get("minItems").is_none());
        assert_eq!(set["items"]["type"], "array");
        assert_eq!(set["items"]["minItems"], 2);
        assert_eq!(set["items"]["maxItems"], 2);
        assert_eq!(set["items"]["items"]["type"], "string");

        let remove = &request["properties"]["remove"];
        assert_eq!(remove["type"], "array");
        assert_eq!(remove["default"], serde_json::json!([]));
        assert!(remove.get("minItems").is_none());
        assert_eq!(remove["items"]["type"], "string");

        let mut response_properties = response["properties"]
            .as_object()
            .expect("bulk response properties")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        response_properties.sort_unstable();
        assert_eq!(response_properties, vec!["matched", "unchanged", "updated"]);
        assert_eq!(
            response["required"],
            serde_json::json!(["matched", "updated", "unchanged"])
        );
        for field in ["matched", "updated", "unchanged"] {
            assert_eq!(response["properties"][field]["type"], "integer");
        }

        let operation = &document["paths"]["/api/notes/bulk-labels"]["post"];
        assert_eq!(operation["tags"], serde_json::json!(["notes"]));
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BulkUpdateNoteLabelsRequest"
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BulkUpdateNoteLabelsResponse"
        );
        let mut statuses = operation["responses"]
            .as_object()
            .expect("bulk response statuses")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        statuses.sort_unstable();
        assert_eq!(statuses, vec!["200", "400", "500"]);
        for status in ["400", "500"] {
            assert_eq!(
                operation["responses"][status]["content"]["text/plain"]["schema"]["type"],
                "string"
            );
        }
    }

    #[test]
    fn openapi_documents_batch_label_contract() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];
        let request = &schemas["BatchUpdateNoteLabelsRequest"];
        let target = &schemas["BatchNoteTargetRequest"];
        let action = &schemas["BatchLabelActionRequest"];
        let response = &schemas["BatchUpdateNoteLabelsResponse"];

        assert_eq!(request["additionalProperties"], false);
        assert_eq!(request["required"], serde_json::json!(["notes", "action"]));
        assert_eq!(request["properties"]["notes"]["minItems"], 1);
        assert_eq!(request["properties"]["notes"]["maxItems"], 1000);
        assert_eq!(
            request["properties"]["notes"]["items"]["$ref"],
            "#/components/schemas/BatchNoteTargetRequest"
        );
        assert_eq!(
            request["properties"]["action"]["$ref"],
            "#/components/schemas/BatchLabelActionRequest"
        );
        assert_eq!(target["additionalProperties"], false);
        assert_eq!(
            target["required"],
            serde_json::json!(["id", "expected_revision"])
        );

        let alternatives = action["oneOf"]
            .as_array()
            .expect("tagged action alternatives");
        assert_eq!(action["discriminator"]["propertyName"], "type");
        assert_eq!(alternatives.len(), 3);
        for (kind, schema_name, fields) in [
            ("add", "BatchLabelActionAddRequest", vec!["key", "value"]),
            (
                "update",
                "BatchLabelActionUpdateRequest",
                vec!["from_key", "key", "value"],
            ),
            ("remove", "BatchLabelActionRemoveRequest", vec!["key"]),
        ] {
            let schema_ref = format!("#/components/schemas/{schema_name}");
            assert!(alternatives
                .iter()
                .any(|variant| variant["$ref"] == schema_ref));
            assert_eq!(action["discriminator"]["mapping"][kind], schema_ref);
            let variant = &schemas[schema_name];
            assert_eq!(variant["additionalProperties"], false);
            assert_eq!(
                variant["properties"]["type"]["enum"],
                serde_json::json!([kind])
            );
            for field in fields {
                assert!(variant["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(field)));
                assert_eq!(variant["properties"][field]["type"], "string");
            }
        }
        assert_eq!(
            response["required"],
            serde_json::json!(["requested", "updated", "unchanged"])
        );

        let operation = &document["paths"]["/api/notes/batch-labels"]["post"];
        assert_eq!(operation["tags"], serde_json::json!(["notes"]));
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BatchUpdateNoteLabelsRequest"
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BatchUpdateNoteLabelsResponse"
        );
        for status in ["400", "404", "409", "500"] {
            assert_eq!(
                operation["responses"][status]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/NoteMutationApiError"
            );
        }
    }

    #[test]
    fn openapi_documents_batch_delete_contract() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];
        let request = &schemas["BatchDeleteNotesRequest"];
        let target = &schemas["BatchNoteTargetRequest"];
        let response = &schemas["BatchDeleteNotesResponse"];

        assert_eq!(request["additionalProperties"], false);
        assert_eq!(request["required"], serde_json::json!(["notes"]));
        assert_eq!(request["properties"]["notes"]["minItems"], 1);
        assert_eq!(request["properties"]["notes"]["maxItems"], 1000);
        assert_eq!(
            request["properties"]["notes"]["items"]["$ref"],
            "#/components/schemas/BatchNoteTargetRequest"
        );
        assert_eq!(
            target["required"],
            serde_json::json!(["id", "expected_revision"])
        );
        assert_eq!(
            response["required"],
            serde_json::json!(["requested", "deleted"])
        );

        let operation = &document["paths"]["/api/notes/batch-delete"]["post"];
        assert_eq!(operation["tags"], serde_json::json!(["notes"]));
        assert_eq!(
            operation["requestBody"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BatchDeleteNotesRequest"
        );
        assert_eq!(
            operation["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/BatchDeleteNotesResponse"
        );
        for status in ["400", "404", "409", "500"] {
            assert_eq!(
                operation["responses"][status]["content"]["application/json"]["schema"]["$ref"],
                "#/components/schemas/NoteMutationApiError"
            );
        }
    }

    #[test]
    fn openapi_documents_list_and_count_queries() {
        let document = note_openapi_document();
        let list = &document["paths"]["/api/notes"]["get"];
        let limit = operation_parameter(list, "limit");
        assert_eq!(limit["required"], false);
        assert_eq!(limit["schema"]["default"], 10);
        assert_eq!(limit["schema"]["minimum"], 0);
        assert_eq!(limit["schema"]["maximum"], 1000);
        let limit_description = limit["description"].as_str().unwrap();
        assert!(limit_description.contains("normalized"));
        assert!(limit_description.contains("clamped"));

        let offset = operation_parameter(list, "offset");
        assert_eq!(offset["required"], false);
        assert_eq!(offset["schema"]["default"], 0);
        assert_eq!(offset["schema"]["minimum"], 0);
        assert!(offset["description"]
            .as_str()
            .unwrap()
            .contains("normalized"));

        assert_eq!(operation_parameter(list, "label")["required"], false);

        let count = &document["paths"]["/api/notes/count"]["get"];
        let count_parameters = count["parameters"].as_array().unwrap();
        assert_eq!(count_parameters.len(), 6);
        assert_eq!(operation_parameter(count, "label")["required"], false);
        for name in ["limit", "offset"] {
            let parameter = operation_parameter(count, name);
            assert_eq!(parameter["required"], false);
            let description = parameter["description"].as_str().unwrap();
            assert!(description.contains("compatibility"));
            assert!(description.contains("do not affect the count"));
        }

        for operation in [list, count] {
            let scope = operation_parameter(operation, "scope");
            assert_eq!(scope["schema"]["default"], "all");
            assert_eq!(
                scope["schema"]["enum"],
                serde_json::json!(["all", "unfiled", "directory"])
            );
            assert_eq!(
                operation_parameter(operation, "directory_id")["required"],
                false
            );
            assert_eq!(
                operation_parameter(operation, "recursive")["schema"]["type"],
                "boolean"
            );
        }

        let bad_query = &count["responses"]["400"]["content"]["text/plain"];
        assert_eq!(bad_query["schema"]["type"], "string");
    }

    #[test]
    fn openapi_documents_label_filter_operators() {
        let document = note_openapi_document();
        let list_label = operation_parameter(&document["paths"]["/api/notes"]["get"], "label")
            ["description"]
            .as_str()
            .unwrap_or_default();
        let count_label =
            operation_parameter(&document["paths"]["/api/notes/count"]["get"], "label")
                ["description"]
                .as_str()
                .unwrap_or_default();
        let search_label = document["components"]["schemas"]["SearchQuery"]["properties"]["label"]
            ["description"]
            .as_str()
            .unwrap_or_default();

        for description in [list_label, count_label, search_label] {
            for operator in ["==", "^=", "$=", "~="] {
                assert!(description.contains(operator), "{description}");
            }
            assert!(description.contains("case-insensitive"), "{description}");
            assert!(description.contains("percent-encoded"), "{description}");
        }
    }

    #[test]
    fn openapi_documents_note_content_type_query() {
        let document = note_openapi_document();
        for path in ["/api/notes/{id}/raw", "/notes/{id}/content"] {
            let operation = &document["paths"][path]["get"];
            let content_type = operation_parameter(operation, "type");
            assert_eq!(content_type["in"], "query");
            assert_eq!(content_type["required"], false);
            assert_eq!(content_type["schema"]["enum"], serde_json::json!(["html"]));
            assert!(content_type["description"]
                .as_str()
                .or_else(|| content_type["schema"]["description"].as_str())
                .unwrap()
                .contains("omission returns Markdown"));
        }
    }

    #[test]
    fn openapi_requires_at_least_one_restore_id() {
        let document = note_openapi_document();
        assert_eq!(
            document["components"]["schemas"]["RestoreNotesRequest"]["properties"]["notes"]
                ["minItems"],
            1
        );
    }

    #[test]
    fn openapi_documents_attachment_transport_contract() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];
        let request = &schemas["AttachmentRequest"];
        let request_properties = if request["properties"].is_object() {
            &request["properties"]
        } else {
            &request["allOf"][0]["properties"]
        };
        let response = &schemas["AttachmentMetadataResponse"];
        let response_properties = response["properties"]
            .as_object()
            .expect("attachment metadata response properties");
        let save = &schemas["SaveNoteRequest"];

        assert_eq!(request_properties["description"]["default"], "");
        assert_eq!(response_properties["description"]["default"], "");
        let mut response_property_keys = response_properties
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        response_property_keys.sort_unstable();
        assert_eq!(
            response_property_keys,
            vec!["description", "id", "mime", "path"]
        );
        assert_eq!(
            schemas["NoteDto"]["properties"]["attachments"]["items"]["$ref"],
            "#/components/schemas/AttachmentMetadataResponse"
        );
        assert_eq!(
            document["paths"]["/api/notes/{id}"]["get"]["responses"]["200"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/NoteDto"
        );
        assert_eq!(
            document["paths"]["/api/notes/{id}"]["put"]["responses"]["200"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/NoteDto"
        );
        assert_eq!(
            save["properties"]["attachments"]["default"],
            serde_json::json!([])
        );
        assert_eq!(
            save["properties"]["labels"]["default"],
            serde_json::json!([])
        );

        let content_base64 = &request_properties["content_base64"];
        assert_eq!(content_base64["contentEncoding"], "base64");
        assert_eq!(
            content_base64["contentMediaType"],
            "application/octet-stream"
        );

        assert_eq!(
            request["allOf"][1]["anyOf"],
            serde_json::json!([
                {
                    "type": "object",
                    "required": ["content"],
                    "properties": {"content": {"type": "string"}}
                },
                {
                    "type": "object",
                    "required": ["content_base64"],
                    "properties": {"content_base64": {"type": "string"}}
                }
            ])
        );

        let request_description = request["description"]
            .as_str()
            .or_else(|| request["allOf"][0]["description"].as_str())
            .unwrap();
        assert!(request_description.contains("at least one of content or content_base64"));
        assert!(request_description.contains("identical bytes"));
    }

    #[test]
    fn openapi_defaults_labels_only_on_save_requests() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];

        assert_eq!(
            schemas["SaveNoteRequest"]["properties"]["labels"]["default"],
            serde_json::json!([])
        );
        for response in ["NoteDto", "NoteListDto", "TrashNoteDto"] {
            assert!(
                schemas[response]["properties"]["labels"]
                    .get("default")
                    .is_none(),
                "{response}.labels must not publish a default"
            );
        }
    }

    #[test]
    fn openapi_documents_required_revisions_and_structured_mutation_errors() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];
        assert!(schemas["UpdateNoteRequest"]["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("expected_revision")));
        assert!(schemas["SearchResultDto"]["required"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("revision")));
        for field in ["labels", "created_at", "updated_at"] {
            assert!(
                schemas["SearchResultDto"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!(field)),
                "SearchResultDto must require {field}"
            );
        }
        assert_eq!(
            schemas["SearchResultDto"]["properties"]["labels"],
            schemas["NoteListDto"]["properties"]["labels"]
        );
        assert_eq!(
            operation_parameter(
                &document["paths"]["/api/notes/{id}"]["delete"],
                "expected_revision"
            )["required"],
            true
        );
        assert_eq!(
            operation_parameter(
                &document["paths"]["/api/trash/{id}"]["delete"],
                "expected_revision"
            )["required"],
            true
        );
        assert_eq!(
            document["paths"]["/api/notes/{id}"]["put"]["responses"]["409"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/NoteMutationApiError"
        );
        assert_eq!(
            schemas["NoteMutationApiError"]["required"],
            serde_json::json!(["code", "message", "details", "retryable"])
        );
    }

    #[test]
    fn openapi_documents_dashboard_categories_and_constrains_label_value_types() {
        let document = note_openapi_document();
        let schemas = &document["components"]["schemas"];

        assert_eq!(
            schemas["DashboardLabelDto"]["properties"]["value_type"]["enum"],
            serde_json::json!(["text", "number", "version", "date", "datetime", "time"])
        );
        assert_eq!(
            schemas["DashboardDto"]["properties"]["categories"]["type"],
            "array"
        );
        assert_eq!(
            schemas["DashboardDto"]["properties"]["categories"]["items"]["$ref"],
            "#/components/schemas/DashboardCategoryDto"
        );
        assert!(schemas["DashboardDto"]["required"]
            .as_array()
            .expect("dashboard required fields")
            .contains(&serde_json::json!("categories")));

        let mut category_fields = schemas["DashboardCategoryDto"]["properties"]
            .as_object()
            .expect("dashboard category properties")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        category_fields.sort_unstable();
        assert_eq!(category_fields, vec!["description", "key", "values"]);
        assert_eq!(
            schemas["DashboardCategoryDto"]["required"],
            serde_json::json!(["key", "description", "values"])
        );
        assert_eq!(
            schemas["DashboardCategoryDto"]["properties"]["values"]["type"],
            "array"
        );
        assert_eq!(
            schemas["DashboardCategoryDto"]["properties"]["values"]["items"]["$ref"],
            "#/components/schemas/DashboardCategoryValueDto"
        );

        let mut value_fields = schemas["DashboardCategoryValueDto"]["properties"]
            .as_object()
            .expect("dashboard category value properties")
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        value_fields.sort_unstable();
        assert_eq!(value_fields, vec!["count", "value"]);
        assert_eq!(
            schemas["DashboardCategoryValueDto"]["required"],
            serde_json::json!(["value", "count"])
        );
    }

    // Builds the real /api/notes router over a fresh temp DB + stub embedder so tests exercise the
    // actual HTTP surface (routing, JSON extractor, status codes, DTO serialization) via oneshot.
    async fn test_app_with_backend() -> (
        Router,
        Arc<Context>,
        Arc<dyn StorageBackend>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let ctx = Arc::new(
            Context::new(
                storage.clone(),
                Arc::new(StubEmbedder),
                Arc::new(FilesystemAttachmentStore::new(
                    dir.path().join("attachments"),
                )),
            )
            .with_note_mutation_notifier(Arc::new(DashboardCacheInvalidator)),
        );
        (
            notes_router::<Arc<Context>>()
                .with_state(ctx.clone())
                .into(),
            ctx,
            storage,
            dir,
        )
    }

    async fn test_app() -> (Router, Arc<Context>, tempfile::TempDir) {
        let (app, ctx, _storage, dir) = test_app_with_backend().await;
        (app, ctx, dir)
    }

    fn test_app_from_backend(
        storage: Arc<dyn StorageBackend>,
        attachments: impl Into<std::path::PathBuf>,
    ) -> Router {
        let ctx = Arc::new(
            Context::new(
                storage,
                Arc::new(StubEmbedder),
                Arc::new(FilesystemAttachmentStore::new(attachments.into())),
            )
            .with_note_mutation_notifier(Arc::new(DashboardCacheInvalidator)),
        );
        notes_router::<Arc<Context>>().with_state(ctx).into()
    }

    fn post(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    fn get_with_etag(uri: &str, etag: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header(axum::http::header::IF_NONE_MATCH, etag)
            .body(Body::empty())
            .unwrap()
    }

    fn put(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn delete(uri: &str) -> Request<Body> {
        Request::builder()
            .method("DELETE")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    async fn save_note_id(app: Router, body: &str) -> String {
        let resp = app.oneshot(post("/api/notes", body)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        json.get("id")
            .and_then(|v| v.as_str())
            .expect("response has id")
            .to_string()
    }

    async fn get_note_json(app: Router, id: &str) -> Value {
        let response = app.oneshot(get(&format!("/api/notes/{id}"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn batch_label_adds_selected_notes_only() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let first_id = save_note_id(
            app.clone(),
            r#"{"title":"First","content":"Body","labels":[["project","existing"]]}"#,
        )
        .await;
        let second_id = save_note_id(
            app.clone(),
            r#"{"title":"Second","content":"Body","labels":[]}"#,
        )
        .await;
        let third_id = save_note_id(
            app.clone(),
            r#"{"title":"Third","content":"Body","labels":[]}"#,
        )
        .await;

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-labels",
                &format!(
                    r#"{{"notes":[{{"id":"{first_id}","expected_revision":1}},{{"id":"{second_id}","expected_revision":1}}],"action":{{"type":"add","key":"project","value":"selected"}}}}"#
                ),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"requested": 2, "updated": 1, "unchanged": 1})
        );
        assert!(get_note_json(app.clone(), &first_id).await["labels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(["project", "existing"])));
        assert!(get_note_json(app.clone(), &second_id).await["labels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(["project", "selected"])));
        assert!(get_note_json(app, &third_id).await["labels"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn batch_label_update_renames_collisions_and_remove_reports_exact_counts() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Rename","content":"Body","labels":[["project","old"],["team","keep"]]}"#,
        )
        .await;

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-labels",
                &format!(
                    r#"{{"notes":[{{"id":"{id}","expected_revision":1}}],"action":{{"type":"update","from_key":"project","key":"team","value":"new"}}}}"#
                ),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes()
            )
            .unwrap(),
            serde_json::json!({"requested": 1, "updated": 1, "unchanged": 0})
        );
        let note = get_note_json(app.clone(), &id).await;
        assert_eq!(note["labels"], serde_json::json!([["team", "new"]]));

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-labels",
                &format!(
                    r#"{{"notes":[{{"id":"{id}","expected_revision":1}}],"action":{{"type":"remove","key":"team"}}}}"#
                ),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes()
            )
            .unwrap(),
            serde_json::json!({"requested": 1, "updated": 1, "unchanged": 0})
        );
        assert!(get_note_json(app, &id).await["labels"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn batch_label_rejects_invalid_targets_without_mutating_any_note() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Target","content":"Body","labels":[["project","original"]]}"#,
        )
        .await;
        let too_many_notes = (0..1001)
            .map(|index| serde_json::json!({"id": format!("missing-{index}"), "expected_revision": 1}))
            .collect::<Vec<_>>();
        let requests = vec![
            serde_json::json!({"notes": [], "action": {"type": "remove", "key": "project"}}),
            serde_json::json!({"notes": [{"id": id, "expected_revision": 1}, {"id": id, "expected_revision": 1}], "action": {"type": "remove", "key": "project"}}),
            serde_json::json!({"notes": [{"id": "  ", "expected_revision": 1}], "action": {"type": "remove", "key": "project"}}),
            serde_json::json!({"notes": too_many_notes, "action": {"type": "remove", "key": "project"}}),
        ];

        for request in requests {
            let response = app
                .clone()
                .oneshot(post("/api/notes/batch-labels", &request.to_string()))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["code"], "invalid_input");
            assert_eq!(body["details"], serde_json::json!({}));
        }

        assert_eq!(
            get_note_json(app, &id).await["labels"],
            serde_json::json!([["project", "original"]])
        );
    }

    #[tokio::test]
    async fn batch_label_preflight_errors_leave_valid_siblings_unchanged() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Sibling","content":"Body","labels":[]}"#,
        )
        .await;
        let sibling_id = save_note_id(
            app.clone(),
            r#"{"title":"Other sibling","content":"Body","labels":[]}"#,
        )
        .await;

        for (notes, expected_status, expected_code) in [
            (
                serde_json::json!([
                    {"id": id, "expected_revision": 1},
                    {"id": "missing", "expected_revision": 1}
                ]),
                StatusCode::NOT_FOUND,
                "not_found",
            ),
            (
                serde_json::json!([
                    {"id": sibling_id, "expected_revision": 1},
                    {"id": id, "expected_revision": 2}
                ]),
                StatusCode::CONFLICT,
                "stale_revision",
            ),
        ] {
            let request = serde_json::json!({
                "notes": notes,
                "action": {"type": "add", "key": "project", "value": "selected"}
            });
            let response = app
                .clone()
                .oneshot(post("/api/notes/batch-labels", &request.to_string()))
                .await
                .unwrap();
            assert_eq!(response.status(), expected_status);
            let body: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(body["code"], expected_code);
            if expected_code == "not_found" {
                assert_eq!(body["details"]["note_id"], "missing");
            } else {
                assert_eq!(body["details"]["note_id"], id);
                assert_eq!(body["details"]["expected_revision"], 2);
                assert_eq!(body["details"]["current_revision"], 1);
            }
            assert!(get_note_json(app.clone(), &id).await["labels"]
                .as_array()
                .unwrap()
                .is_empty());
            assert!(get_note_json(app.clone(), &sibling_id).await["labels"]
                .as_array()
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn batch_label_rejects_invalid_typed_destinations_without_partial_changes() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, ctx, _dir) = test_app().await;
        note_pipelines::define_label_key_with_type(
            &ctx,
            "priority",
            "Priority score",
            note_core::LabelValueType::Number,
        )
        .await
        .unwrap();
        let first_id = save_note_id(
            app.clone(),
            r#"{"title":"First","content":"Body","labels":[]}"#,
        )
        .await;
        let second_id = save_note_id(
            app.clone(),
            r#"{"title":"Second","content":"Body","labels":[]}"#,
        )
        .await;
        let request = serde_json::json!({
            "notes": [
                {"id": first_id, "expected_revision": 1},
                {"id": second_id, "expected_revision": 1}
            ],
            "action": {"type": "add", "key": "priority", "value": "urgent"}
        });
        let response = app
            .clone()
            .oneshot(post("/api/notes/batch-labels", &request.to_string()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["code"], "invalid_input");
        for id in [first_id, second_id] {
            assert!(get_note_json(app.clone(), &id).await["labels"]
                .as_array()
                .unwrap()
                .is_empty());
        }
    }

    #[tokio::test]
    async fn batch_label_rejects_invalid_json_shapes_with_safe_structured_errors() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        for (body, code) in [
            (
                r#"{"notes":[{"id":"note","expected_revision":1}],"action":{"type":"add","key":"project","value":"x"},"unknown":true}"#,
                "invalid_input",
            ),
            (
                r#"{"notes":[{"id":"note","expected_revision":1,"unknown":true}],"action":{"type":"remove","key":"project"}}"#,
                "invalid_input",
            ),
            (
                r#"{"notes":[{"id":"note","expected_revision":1}],"action":{"type":"remove","key":"project","value":"x"}}"#,
                "invalid_input",
            ),
            (
                r#"{"notes":[{"id":"note"}],"action":{"type":"remove","key":"project"}}"#,
                "expected_revision_required",
            ),
            (r#"{"notes": "#, "invalid_input"),
        ] {
            let response = app
                .clone()
                .oneshot(post("/api/notes/batch-labels", body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let error: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(error["code"], code, "{body}");
            assert_eq!(error["details"], serde_json::json!({}));
            assert!(!error.to_string().contains("unknown field"));
        }
    }

    #[tokio::test]
    async fn batch_label_sanitizes_storage_failures() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let app = test_app_from_backend(
            Arc::new(FailingBeginStorageBackend { inner: backend }),
            dir.path().join("attachments"),
        );
        let response = app
            .oneshot(post(
                "/api/notes/batch-labels",
                r#"{"notes":[{"id":"note","expected_revision":1}],"action":{"type":"remove","key":"project"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body["code"], "storage_failure");
        assert_eq!(body["message"], "note storage operation failed");
        assert_eq!(body["details"], serde_json::json!({}));
        assert!(!body
            .to_string()
            .contains("private repository failure detail"));
    }

    #[tokio::test]
    async fn batch_label_sanitizes_typed_validation_when_rollback_fails() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let setup_app =
            test_app_from_backend(backend.clone(), dir.path().join("setup-attachments"));
        let setup_ctx = Arc::new(Context::new(
            backend.clone(),
            Arc::new(StubEmbedder),
            Arc::new(FilesystemAttachmentStore::new(
                dir.path().join("setup-context-attachments"),
            )),
        ));
        note_pipelines::define_label_key_with_type(
            &setup_ctx,
            "priority",
            "Priority score",
            note_core::LabelValueType::Number,
        )
        .await
        .unwrap();
        let id = save_note_id(
            setup_app,
            r#"{"title":"Typed rollback","content":"Body","labels":[]}"#,
        )
        .await;
        let app = test_app_from_backend(
            Arc::new(RollbackFailingStorageBackend { inner: backend }),
            dir.path().join("failing-attachments"),
        );

        let response = app
            .oneshot(post(
                "/api/notes/batch-labels",
                &serde_json::json!({
                    "notes": [{"id": id, "expected_revision": 1}],
                    "action": {"type": "add", "key": "priority", "value": "urgent"}
                })
                .to_string(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let error: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            error,
            serde_json::json!({
                "code": "storage_failure",
                "message": "note storage operation failed",
                "details": {},
                "retryable": true
            })
        );
        let error = error.to_string();
        assert!(!error.contains("ROLLBACK-SECRET-42"));
        assert!(!error.contains("urgent"));
        assert!(!error.contains("private"));
    }

    #[tokio::test]
    async fn batch_label_invalidates_dashboard_only_when_a_note_changes() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Cache","content":"Body","labels":[["project","existing"]]}"#,
        )
        .await;
        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-labels",
                &format!(
                    r#"{{"notes":[{{"id":"{id}","expected_revision":1}}],"action":{{"type":"add","key":"project","value":"other"}}}}"#
                ),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes()
            )
            .unwrap(),
            serde_json::json!({"requested": 1, "updated": 0, "unchanged": 1})
        );
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-labels",
                r#"{"notes":[],"action":{"type":"remove","key":"project"}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(error["code"], "invalid_input");
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let response = app
            .oneshot(post(
                "/api/notes/batch-labels",
                &format!(
                    r#"{{"notes":[{{"id":"{id}","expected_revision":1}}],"action":{{"type":"update","from_key":"project","key":"project","value":"changed"}}}}"#
                ),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before + 1
        );
    }

    #[tokio::test]
    async fn batch_delete_moves_only_selected_notes_to_trash_and_invalidates_once() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let first_id = save_note_id(
            app.clone(),
            r#"{"title":"First","content":"Body","labels":[]}"#,
        )
        .await;
        let second_id = save_note_id(
            app.clone(),
            r#"{"title":"Second","content":"Body","labels":[]}"#,
        )
        .await;
        let third_id = save_note_id(
            app.clone(),
            r#"{"title":"Third","content":"Body","labels":[]}"#,
        )
        .await;
        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-delete",
                &serde_json::json!({
                    "notes": [
                        {"id": first_id, "expected_revision": 1},
                        {"id": second_id, "expected_revision": 1}
                    ]
                })
                .to_string(),
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &response.into_body().collect().await.unwrap().to_bytes()
            )
            .unwrap(),
            serde_json::json!({"requested": 2, "deleted": 2})
        );
        for id in [&first_id, &second_id] {
            assert_eq!(
                app.clone()
                    .oneshot(get(&format!("/api/notes/{id}")))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(get_note_json(app.clone(), &third_id).await["revision"], 1);
        let trash = app.clone().oneshot(get("/api/trash")).await.unwrap();
        let trash: Value =
            serde_json::from_slice(&trash.into_body().collect().await.unwrap().to_bytes()).unwrap();
        for id in [&first_id, &second_id] {
            assert!(trash
                .as_array()
                .unwrap()
                .iter()
                .any(|note| note["id"] == *id && note["revision"] == 2));
        }
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before + 1
        );
    }

    #[tokio::test]
    async fn batch_delete_preflight_errors_leave_every_note_active() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let first_id = save_note_id(
            app.clone(),
            r#"{"title":"First","content":"Body","labels":[]}"#,
        )
        .await;
        let second_id = save_note_id(
            app.clone(),
            r#"{"title":"Second","content":"Body","labels":[]}"#,
        )
        .await;
        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);

        for (notes, status, code, details) in [
            (
                serde_json::json!([
                    {"id": first_id, "expected_revision": 1},
                    {"id": "missing", "expected_revision": 1}
                ]),
                StatusCode::NOT_FOUND,
                "not_found",
                serde_json::json!({"note_id": "missing"}),
            ),
            (
                serde_json::json!([
                    {"id": first_id, "expected_revision": 1},
                    {"id": second_id, "expected_revision": 2}
                ]),
                StatusCode::CONFLICT,
                "stale_revision",
                serde_json::json!({"note_id": second_id, "expected_revision": 2, "current_revision": 1}),
            ),
        ] {
            let response = app
                .clone()
                .oneshot(post(
                    "/api/notes/batch-delete",
                    &serde_json::json!({"notes": notes}).to_string(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            let error: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(error["code"], code);
            assert_eq!(error["details"], details);
            assert_eq!(get_note_json(app.clone(), &first_id).await["revision"], 1);
            assert_eq!(get_note_json(app.clone(), &second_id).await["revision"], 1);
        }
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );
    }

    #[tokio::test]
    async fn batch_delete_rejects_invalid_targets_and_json_without_mutation() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Target","content":"Body","labels":[]}"#,
        )
        .await;
        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);
        let too_many = (0..1001)
            .map(|index| serde_json::json!({"id": format!("note-{index}"), "expected_revision": 1}))
            .collect::<Vec<_>>();

        for (body, code) in [
            (serde_json::json!({"notes": []}).to_string(), "invalid_input"),
            (serde_json::json!({"notes": [{"id": "  ", "expected_revision": 1}]}).to_string(), "invalid_input"),
            (serde_json::json!({"notes": [{"id": id, "expected_revision": 1}, {"id": id, "expected_revision": 1}]}).to_string(), "invalid_input"),
            (serde_json::json!({"notes": too_many}).to_string(), "invalid_input"),
            (r#"{"notes":[{"id":"note","expected_revision":1}],"unknown":true}"#.to_string(), "invalid_input"),
            (r#"{"notes":[{"id":"note","expected_revision":1,"unknown":true}]}"#.to_string(), "invalid_input"),
            (r#"{"notes":[{"id":"note"}]}"#.to_string(), "expected_revision_required"),
            (r#"{"notes":"#.to_string(), "invalid_input"),
        ] {
            let response = app
                .clone()
                .oneshot(post("/api/notes/batch-delete", &body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let error: Value = serde_json::from_slice(
                &response.into_body().collect().await.unwrap().to_bytes(),
            )
            .unwrap();
            assert_eq!(error["code"], code, "{body}");
            assert_eq!(error["details"], serde_json::json!({}));
        }
        assert_eq!(get_note_json(app.clone(), &id).await["revision"], 1);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );
    }

    #[tokio::test]
    async fn batch_delete_rejects_already_deleted_and_sanitizes_storage_failures() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let deleted_id = save_note_id(
            app.clone(),
            r#"{"title":"Deleted","content":"Body","labels":[]}"#,
        )
        .await;
        let active_id = save_note_id(
            app.clone(),
            r#"{"title":"Active","content":"Body","labels":[]}"#,
        )
        .await;
        let response = app
            .clone()
            .oneshot(delete(&format!(
                "/api/notes/{deleted_id}?expected_revision=1"
            )))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);
        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/batch-delete",
                &serde_json::json!({
                    "notes": [
                        {"id": deleted_id, "expected_revision": 2},
                        {"id": active_id, "expected_revision": 1}
                    ]
                })
                .to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let error: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(error["code"], "not_found");
        assert_eq!(error["details"]["note_id"], deleted_id);
        assert_eq!(get_note_json(app, &active_id).await["revision"], 1);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let failing = test_app_from_backend(
            Arc::new(FailingBeginStorageBackend { inner: backend }),
            dir.path().join("attachments"),
        );
        let response = failing
            .oneshot(post(
                "/api/notes/batch-delete",
                r#"{"notes":[{"id":"note","expected_revision":1}]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let error: Value =
            serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(error["code"], "storage_failure");
        assert_eq!(error["details"], serde_json::json!({}));
        assert!(!error
            .to_string()
            .contains("private repository failure detail"));
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );
    }

    #[tokio::test]
    async fn batch_delete_sanitizes_preflight_errors_when_rollback_fails() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let setup_app =
            test_app_from_backend(backend.clone(), dir.path().join("setup-attachments"));
        let id = save_note_id(
            setup_app,
            r#"{"title":"Rollback target","content":"Body","labels":[]}"#,
        )
        .await;
        let app = test_app_from_backend(
            Arc::new(RollbackFailingStorageBackend { inner: backend }),
            dir.path().join("failing-attachments"),
        );

        for notes in [
            serde_json::json!([{"id": "missing", "expected_revision": 1}]),
            serde_json::json!([{"id": id, "expected_revision": 2}]),
        ] {
            let response = app
                .clone()
                .oneshot(post(
                    "/api/notes/batch-delete",
                    &serde_json::json!({"notes": notes}).to_string(),
                ))
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let error: Value =
                serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes())
                    .unwrap();
            assert_eq!(
                error,
                serde_json::json!({
                    "code": "storage_failure",
                    "message": "note storage operation failed",
                    "details": {},
                    "retryable": true
                })
            );
            let error = error.to_string();
            assert!(!error.contains("ROLLBACK-SECRET-42"));
            assert!(!error.contains("private"));
        }
    }

    #[tokio::test]
    async fn save_note_returns_200_with_id() {
        let (app, _ctx, _dir) = test_app().await;
        let resp = app
            .oneshot(post(
                "/api/notes",
                r#"{"title":"T","content":"C","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| !s.is_empty())
            .unwrap_or(false));
    }

    #[tokio::test]
    async fn bulk_label_update_adds_replaces_and_reports_noops() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let mut ids = Vec::new();
        for body in [
            r#"{"title":"Add","content":"Body","labels":[["type","ietf-rfc"],["owner","protocols"]]}"#,
            r#"{"title":"Replace","content":"Body","labels":[["type","ietf-rfc"],["owner","protocols"],["project","old"]]}"#,
            r#"{"title":"Noop","content":"Body","labels":[["type","ietf-rfc"],["owner","protocols"],["project","IETF-RFC"]]}"#,
        ] {
            ids.push(save_note_id(app.clone(), body).await);
        }

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["project","IETF-RFC"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"matched": 3, "updated": 2, "unchanged": 1})
        );

        for id in ids {
            let response = app
                .clone()
                .oneshot(get(&format!("/api/notes/{id}")))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let note: Value = serde_json::from_slice(&body).unwrap();
            assert!(note["labels"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(["project", "IETF-RFC"])));
            assert!(note["labels"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(["owner", "protocols"])));
        }
    }

    #[tokio::test]
    async fn bulk_label_update_removes_from_active_notes_and_preserves_note_state() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, storage, _dir) = test_app_with_backend().await;
        let first_id = save_note_id(
            app.clone(),
            r#"{"title":"Remove A","content":"Original A","attachments":[{"id":"source","path":"source.txt","mime":"text/plain","description":"source payload","content":"attachment body"}],"labels":[["type","ietf-rfc"],["project","ietf"],["owner","protocols"],["status","ready"]]}"#,
        )
        .await;
        let second_id = save_note_id(
            app.clone(),
            r#"{"title":"Remove B","content":"Original B","labels":[["type","ietf-rfc"],["owner","protocols"],["status","ready"]]}"#,
        )
        .await;
        let deleted_id = save_note_id(
            app.clone(),
            r#"{"title":"Deleted","content":"Deleted body","labels":[["type","ietf-rfc"],["owner","deleted-owner"]]}"#,
        )
        .await;
        let deleted = app
            .clone()
            .oneshot(delete(&format!(
                "/api/notes/{deleted_id}?expected_revision=1"
            )))
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

        let first_before = get_note_json(app.clone(), &first_id).await;
        let second_before = get_note_json(app.clone(), &second_id).await;
        let session = storage.session().await.unwrap();
        let first_chunks_before = session.list_note_chunks(&first_id).await.unwrap();
        let second_chunks_before = session.list_note_chunks(&second_id).await.unwrap();
        let deleted_labels_before = session.labels_for_note(&deleted_id).await.unwrap();
        drop(session);
        let attachment_before = app
            .clone()
            .oneshot(get(&format!(
                "/api/notes/{first_id}/attachments/source.txt"
            )))
            .await
            .unwrap();
        assert_eq!(attachment_before.status(), StatusCode::OK);
        let attachment_before = attachment_before
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","remove":["type"]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"matched": 2, "updated": 2, "unchanged": 0})
        );

        let first_after = get_note_json(app.clone(), &first_id).await;
        let second_after = get_note_json(app.clone(), &second_id).await;
        for (before, after) in [
            (&first_before, &first_after),
            (&second_before, &second_after),
        ] {
            assert_eq!(after["title"], before["title"]);
            assert_eq!(after["content"], before["content"]);
            assert_eq!(after["attachments"], before["attachments"]);
            assert_eq!(after["created_at"], before["created_at"]);
            assert_eq!(after["revision"], before["revision"]);
            assert!(after["updated_at"].as_i64().unwrap() > before["updated_at"].as_i64().unwrap());
            let labels = after["labels"].as_array().unwrap();
            assert!(!labels.iter().any(|label| label[0] == "type"));
            assert!(labels.contains(&serde_json::json!(["owner", "protocols"])));
            assert!(labels.contains(&serde_json::json!(["status", "ready"])));
        }
        assert!(first_after["labels"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(["project", "ietf"])));

        let session = storage.session().await.unwrap();
        assert_eq!(
            session.list_note_chunks(&first_id).await.unwrap(),
            first_chunks_before
        );
        assert_eq!(
            session.list_note_chunks(&second_id).await.unwrap(),
            second_chunks_before
        );
        assert_eq!(
            session.labels_for_note(&deleted_id).await.unwrap(),
            deleted_labels_before
        );
        drop(session);

        let attachment_after = app
            .oneshot(get(&format!(
                "/api/notes/{first_id}/attachments/source.txt"
            )))
            .await
            .unwrap();
        assert_eq!(attachment_after.status(), StatusCode::OK);
        let attachment_after = attachment_after
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(attachment_after, attachment_before);
    }

    #[tokio::test]
    async fn bulk_label_update_counts_mixed_set_and_remove_once_per_note() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        let ids = [
            save_note_id(
                app.clone(),
                r#"{"title":"Mixed A","content":"Body","labels":[["type","ietf-rfc"],["owner","protocols"],["project","old"]]}"#,
            )
            .await,
            save_note_id(
                app.clone(),
                r#"{"title":"Mixed B","content":"Body","labels":[["type","ietf-rfc"],["owner","protocols"]]}"#,
            )
            .await,
        ];

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["project","ietf-rfc"]],"remove":["owner"]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"matched": 2, "updated": 2, "unchanged": 0})
        );

        for id in ids {
            let note = get_note_json(app.clone(), &id).await;
            let labels = note["labels"].as_array().unwrap();
            assert!(labels.contains(&serde_json::json!(["project", "ietf-rfc"])));
            assert!(labels.contains(&serde_json::json!(["type", "ietf-rfc"])));
            assert!(!labels.iter().any(|label| label[0] == "owner"));
        }
    }

    #[tokio::test]
    async fn bulk_label_update_zero_matches_does_not_create_catalog_entries() {
        let (app, ctx, _dir) = test_app().await;

        let response = app
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=not-present","set":[["project","IETF-RFC"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"matched": 0, "updated": 0, "unchanged": 0})
        );
        assert!(list_label_keys(&ctx).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn bulk_label_update_rejects_caller_errors_and_unknown_fields() {
        let (app, ctx, _dir) = test_app().await;
        note_pipelines::define_label_key_with_type(
            &ctx,
            "priority",
            "Priority score",
            note_core::LabelValueType::Number,
        )
        .await
        .unwrap();
        save_note_id(
            app.clone(),
            r#"{"title":"Typed","content":"Body","labels":[["type","ietf-rfc"]]}"#,
        )
        .await;

        for (body, expected_message) in [
            (
                r#"{"selector":"   ","set":[["project","IETF-RFC"]]}"#,
                "selector must not be empty",
            ),
            (
                r#"{"selector":"type=ietf-rfc&&owner=protocols","set":[["project","IETF-RFC"]]}"#,
                "label selector is malformed",
            ),
            (
                r#"{"selector":"type=ietf-rfc","set":[],"remove":[]}"#,
                "at least one label set or remove mutation is required",
            ),
            (
                r#"{"selector":"type=ietf-rfc","set":[["project","one"],["project","two"]]}"#,
                "duplicate label assignment key: project",
            ),
            (
                r#"{"selector":"type=ietf-rfc","remove":["owner","owner"]}"#,
                "duplicate label removal key: owner",
            ),
            (
                r#"{"selector":"type=ietf-rfc","set":[["owner","new"]],"remove":["owner"]}"#,
                "label key cannot be both set and removed: owner",
            ),
            (
                r#"{"selector":"type=ietf-rfc","set":[["bad$key","value"]]}"#,
                "label key must not contain selector-reserved character: $",
            ),
            (
                r#"{"selector":"type=ietf-rfc","set":[["priority","urgent"]]}"#,
                "invalid value for label priority: urgent is not number",
            ),
        ] {
            let response = app
                .clone()
                .oneshot(post("/api/notes/bulk-labels", body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let response_body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                std::str::from_utf8(&response_body).unwrap(),
                expected_message
            );
        }

        for body in [
            r#"{"selector":"type=ietf-rfc","set":[["project","IETF-RFC"]],"unknown":true}"#,
            r#"{"selector":"type=ietf-rfc","set":[["project","IETF-RFC"]]"#,
        ] {
            let response = app
                .clone()
                .oneshot(post("/api/notes/bulk-labels", body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            let response_body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                &response_body[..],
                b"invalid bulk note label update request"
            );
        }
    }

    #[tokio::test]
    async fn bulk_label_update_invalidates_dashboard_only_when_a_note_changes() {
        let _bulk_guard = BULK_TEST_LOCK.lock().await;
        let (app, _ctx, _dir) = test_app().await;
        save_note_id(
            app.clone(),
            r#"{"title":"Cache","content":"Body","labels":[["type","ietf-rfc"],["project","IETF-RFC"]]}"#,
        )
        .await;

        let invalidations_before = BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst);

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["project","IETF-RFC"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=missing","set":[["project","other"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","remove":["owner","never-known"]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            serde_json::json!({"matched": 1, "updated": 0, "unchanged": 1})
        );
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before
        );

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["project","changed"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before + 1
        );

        let response = app
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","remove":["type"]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            BULK_DASHBOARD_CACHE_INVALIDATIONS.load(Ordering::SeqCst),
            invalidations_before + 2
        );
    }

    #[tokio::test]
    async fn bulk_label_update_sanitizes_storage_failures() {
        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let failing: Arc<dyn StorageBackend> =
            Arc::new(FailingBeginStorageBackend { inner: backend });
        let app = test_app_from_backend(failing, dir.path().join("attachments"));

        let response = app
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["project","IETF-RFC"]]}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"bulk note label update failed");
        assert!(!String::from_utf8_lossy(&body).contains("private repository failure detail"));
    }

    #[tokio::test]
    async fn bulk_label_update_sanitizes_typed_validation_with_rollback_failure() {
        let dir = tempfile::tempdir().unwrap();
        let backend: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let base_app = test_app_from_backend(backend.clone(), dir.path().join("base-attachments"));
        let base_ctx = Arc::new(Context::new(
            backend.clone(),
            Arc::new(StubEmbedder),
            Arc::new(FilesystemAttachmentStore::new(
                dir.path().join("setup-attachments"),
            )),
        ));
        note_pipelines::define_label_key_with_type(
            &base_ctx,
            "priority",
            "Priority score",
            note_core::LabelValueType::Number,
        )
        .await
        .unwrap();
        save_note_id(
            base_app,
            r#"{"title":"Typed rollback","content":"Body","labels":[["type","ietf-rfc"]]}"#,
        )
        .await;
        let failing: Arc<dyn StorageBackend> =
            Arc::new(RollbackFailingStorageBackend { inner: backend });
        let app = test_app_from_backend(failing, dir.path().join("failing-attachments"));

        let response = app
            .oneshot(post(
                "/api/notes/bulk-labels",
                r#"{"selector":"type=ietf-rfc","set":[["priority","urgent"]]}"#,
            ))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"bulk note label update failed");
        assert!(!String::from_utf8_lossy(&body).contains("ROLLBACK-SECRET-42"));
    }

    #[tokio::test]
    async fn empty_title_returns_400() {
        let (app, _ctx, _dir) = test_app().await;
        let resp = app
            .oneshot(post(
                "/api/notes",
                r#"{"title":"","content":"C","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn duplicate_labels_return_conflict() {
        let (app, ctx, _dir) = test_app().await;
        note_pipelines::update_system_config(
            &ctx,
            &note_core::SystemConfig {
                sync: note_core::sync::SyncConfig::default(),
                category_labels: Vec::new(),
                search: note_core::SearchConfig::default(),
                duplicate_check: note_core::DuplicateCheckConfig {
                    enabled: true,
                    rules: vec![note_core::DuplicateCheckRule {
                        terms: vec![
                            note_core::DuplicateCheckTerm {
                                key: "skill-name".to_string(),
                                value: None,
                            },
                            note_core::DuplicateCheckTerm {
                                key: "version".to_string(),
                                value: None,
                            },
                        ],
                    }],
                },
            },
        )
        .await
        .unwrap();
        let body = r#"{"title":"T","content":"C","labels":[["skill-name","zddi-hooks"],["version","1.0.0"]]}"#;
        let first = app.clone().oneshot(post("/api/notes", body)).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);

        let duplicate = app.oneshot(post("/api/notes", body)).await.unwrap();
        assert_eq!(duplicate.status(), StatusCode::CONFLICT);
        let bytes = duplicate.into_body().collect().await.unwrap().to_bytes();
        let message = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(message.contains("skill-name=zddi-hooks + version=1.0.0"));
    }

    // An unknown label key is auto-created on save (docs/design.md §6), so this succeeds (200)
    // rather than 400 — only genuinely invalid input (e.g. empty title) is a 400.
    #[tokio::test]
    async fn unknown_label_key_is_auto_created_returns_200() {
        let (app, _ctx, _dir) = test_app().await;
        let resp = app
            .oneshot(post(
                "/api/notes",
                r#"{"title":"T","content":"C","labels":[["nope","v"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn selector_reserved_label_key_returns_400() {
        let (app, _ctx, _dir) = test_app().await;
        let resp = app
            .oneshot(post(
                "/api/notes",
                r#"{"title":"T","content":"C","labels":[["project$name","v"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn malformed_exact_label_selectors_return_400_without_broadening_reads() {
        let (app, _ctx, _dir) = test_app().await;
        for uri in [
            "/api/notes?label=~%3D%3Dsecret",
            "/api/notes/count?label=status%3Dready%26~project%3D%3D%25ZZ",
        ] {
            let response = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"malformed exact label selector");
        }

        for body in [
            r#"{"query":"anything","limit":10,"label":"status=ready&~==secret"}"#,
            r#"{"query":"","limit":10,"label":"~==secret"}"#,
            r#"{"query":"anything","limit":0,"label":"~==secret"}"#,
        ] {
            let response = app
                .clone()
                .oneshot(post("/api/notes/search", body))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&body[..], b"malformed exact label selector");
        }
    }

    #[tokio::test]
    async fn list_notes_returns_newest_first() {
        let (app, _ctx, _dir) = test_app().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"First","content":"C1","labels":[]}"#,
            ))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Second","content":"C2","labels":[]}"#,
            ))
            .await
            .unwrap();

        let resp = app.oneshot(get("/api/notes")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let notes = arr.as_array().expect("response is a JSON array");
        assert_eq!(notes.len(), 2);
        assert_eq!(
            notes[0].get("title").and_then(|v| v.as_str()),
            Some("Second")
        );
        assert!(notes[0].get("content").is_none());
    }

    #[tokio::test]
    async fn list_notes_defaults_to_ten_and_counts_total() {
        let (app, _ctx, _dir) = test_app().await;
        for idx in 0..12 {
            app.clone()
                .oneshot(post(
                    "/api/notes",
                    &format!(r#"{{"title":"N{idx}","content":"C{idx}","labels":[]}}"#),
                ))
                .await
                .unwrap();
        }

        let resp = app.clone().oneshot(get("/api/notes")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let notes: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(notes.len(), 10);
        assert!(notes.iter().all(|note| note.get("content").is_none()));

        let resp = app.oneshot(get("/api/notes/count")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("total").and_then(|v| v.as_u64()), Some(12));
    }

    #[tokio::test]
    async fn count_notes_rejects_invalid_pagination_query_values() {
        let (app, _ctx, _dir) = test_app().await;

        for uri in [
            "/api/notes/count?limit=invalid",
            "/api/notes/count?offset=invalid",
        ] {
            let response = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(
                response
                    .headers()
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some("text/plain; charset=utf-8"),
                "{uri}"
            );
            let body = response.into_body().collect().await.unwrap().to_bytes();
            let body = std::str::from_utf8(&body).unwrap();
            assert!(
                body.contains("Failed to deserialize query string"),
                "{uri}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn dashboard_cache_invalidation_prevents_stale_fill_publish() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        *dashboard_cache().write().await = None;
        let (_app, ctx, _dir) = test_app().await;
        let cache_context = Arc::downgrade(&ctx);
        let fill_generation = dashboard_cache_generation();

        let ready = Arc::new(tokio::sync::Barrier::new(2));
        let release = Arc::new(tokio::sync::Barrier::new(2));
        let fill = tokio::spawn({
            let ready = ready.clone();
            let release = release.clone();
            async move {
                ready.wait().await;
                release.wait().await;
                publish_dashboard_cache(
                    fill_generation,
                    cache_context,
                    DashboardDto {
                        note_count: 1,
                        embedded_note_count: 0,
                        embedding_note: None,
                        label_count: 0,
                        last_updated_at: None,
                        labels: Vec::new(),
                        categories: Vec::new(),
                        recent_updates: Vec::new(),
                    },
                )
                .await;
            }
        });

        ready.wait().await;
        invalidate_dashboard_cache();
        release.wait().await;
        fill.await.unwrap();

        assert_ne!(fill_generation, dashboard_cache_generation());
        assert!(
            cached_dashboard(Instant::now(), &ctx).await.is_none(),
            "a fill started before invalidation must not become a valid cache hit"
        );
        assert!(dashboard_cache().read().await.is_none());
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn dashboard_etag_returns_304_and_changes_after_invalidation() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        let (app, _ctx, _dir) = test_app().await;

        let first = app.clone().oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let first_etag = first.headers()[axum::http::header::ETAG]
            .to_str()
            .unwrap()
            .to_string();

        let unchanged = app
            .clone()
            .oneshot(get_with_etag("/api/dashboard", &first_etag))
            .await
            .unwrap();
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(unchanged.headers()[axum::http::header::ETAG], first_etag);
        assert!(unchanged
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .is_empty());

        let saved = app
            .clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Changed","content":"Body","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(saved.status(), StatusCode::OK);
        let changed = app
            .oneshot(get_with_etag("/api/dashboard", &first_etag))
            .await
            .unwrap();
        assert_eq!(changed.status(), StatusCode::OK);
        assert_ne!(changed.headers()[axum::http::header::ETAG], first_etag);
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn concurrent_cold_dashboard_requests_share_one_full_load() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        *dashboard_cache().write().await = None;
        DASHBOARD_FULL_LOADS.store(0, std::sync::atomic::Ordering::SeqCst);
        DASHBOARD_LOAD_TEST_GENERATION.store(u64::MAX, std::sync::atomic::Ordering::SeqCst);
        let (app, ctx, _dir) = test_app().await;
        DASHBOARD_LOAD_TEST_CONTEXT.store(
            Arc::as_ptr(&ctx) as usize,
            std::sync::atomic::Ordering::SeqCst,
        );

        let (first, second) = tokio::join!(
            app.clone().oneshot(get("/api/dashboard")),
            app.oneshot(get("/api/dashboard"))
        );
        assert_eq!(first.unwrap().status(), StatusCode::OK);
        assert_eq!(second.unwrap().status(), StatusCode::OK);
        assert_eq!(
            DASHBOARD_FULL_LOADS.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        DASHBOARD_LOAD_TEST_CONTEXT.store(0, std::sync::atomic::Ordering::SeqCst);
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn dashboard_cache_never_crosses_sequential_contexts() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        let (first_app, first_ctx, first_dir) = test_app().await;
        let first = first_app.oneshot(get("/api/dashboard")).await.unwrap();
        let body = first.into_body().collect().await.unwrap().to_bytes();
        let first_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(first_json["note_count"], 0);
        drop(first_ctx);
        drop(first_dir);

        let (second_app, _second_ctx, storage, _second_dir) = test_app_with_backend().await;
        let session = storage.session().await.unwrap();
        session
            .insert_note(NewNote {
                id: "second-context-note",
                title: "Second context",
                content: "Body",
                attachments: &[],
                created_at: 1,
                updated_at: 1,
                note_revision: 1,
                deleted_at: None,
            })
            .await
            .unwrap();
        let second = second_app.oneshot(get("/api/dashboard")).await.unwrap();
        let body = second.into_body().collect().await.unwrap().to_bytes();
        let second_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(second_json["note_count"], 1);
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn dashboard_uses_summary_data_and_invalidates_after_note_write() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        let (app, ctx, storage, _dir) = test_app_with_backend().await;

        let resp = app.clone().oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("note_count").and_then(|v| v.as_u64()), Some(0));
        assert_eq!(
            json.get("embedded_note_count").and_then(|v| v.as_u64()),
            Some(0)
        );
        assert!(json.get("embedding_note").unwrap().is_null());
        assert_eq!(json["categories"], serde_json::json!([]));

        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Dashboard","content":"C","labels":[["type","note"]]}"#,
            ))
            .await
            .unwrap();

        let resp = app.clone().oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let queued_etag = resp.headers()[axum::http::header::ETAG]
            .to_str()
            .unwrap()
            .to_string();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("note_count").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(json.get("label_count").and_then(|v| v.as_u64()), Some(1));
        let labels = json
            .get("labels")
            .and_then(|v| v.as_array())
            .expect("labels array");
        let label = labels
            .iter()
            .find(|label| label.get("key").and_then(|v| v.as_str()) == Some("type"))
            .expect("type label");
        assert_eq!(label.get("count").and_then(|v| v.as_u64()), Some(1));
        let recent = json
            .get("recent_updates")
            .and_then(|v| v.as_array())
            .expect("recent updates");
        assert_eq!(
            recent[0].get("title").and_then(|v| v.as_str()),
            Some("Dashboard")
        );

        let transaction = storage.begin(TransactionMode::Immediate).await.unwrap();
        assert_eq!(
            transaction
                .claim_pending_embedding_jobs(1, 2000)
                .await
                .unwrap()
                .len(),
            1
        );
        transaction.commit().await.unwrap();
        let resp = app
            .clone()
            .oneshot(get_with_etag("/api/dashboard", &queued_etag))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let processing_etag = resp.headers()[axum::http::header::ETAG]
            .to_str()
            .unwrap()
            .to_string();
        assert_ne!(processing_etag, queued_etag);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["embedding_note"]["title"].as_str(), Some("Dashboard"));
        assert_eq!(json["embedded_note_count"].as_u64(), Some(0));

        note_pipelines::requeue_processing_embedding_jobs(&ctx)
            .await
            .unwrap();
        assert_eq!(
            note_pipelines::drain_embedding_jobs(&ctx, 10)
                .await
                .unwrap(),
            1
        );
        let resp = app
            .oneshot(get_with_etag("/api/dashboard", &processing_etag))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_ne!(resp.headers()[axum::http::header::ETAG], processing_etag);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json["embedding_note"].is_null());
        assert_eq!(json["embedded_note_count"].as_u64(), Some(1));
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn dashboard_categories_reflect_config_and_invalidate_cache() {
        let _dashboard_guard = DASHBOARD_TEST_LOCK.lock().await;
        invalidate_dashboard_cache();
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let ctx = Arc::new(
            Context::new(
                storage,
                Arc::new(StubEmbedder),
                Arc::new(FilesystemAttachmentStore::new(
                    dir.path().join("attachments"),
                )),
            )
            .with_note_mutation_notifier(Arc::new(DashboardCacheInvalidator)),
        );
        let app: Router = notes_router::<Arc<Context>>()
            .merge(crate::system_api::system_router::<Arc<Context>>())
            .with_state(ctx)
            .into();

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Category note","content":"C","labels":[["project","yellow-dog"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Second category note","content":"C","labels":[["project","sigma"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app.clone().oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let dashboard: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(dashboard["categories"], serde_json::json!([]));

        let response = app
            .clone()
            .oneshot(put(
                "/api/system/config",
                r#"{"category_labels":["project"],"duplicate_check":{"enabled":false,"rules":[]}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = app.clone().oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let dashboard: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            dashboard["categories"],
            serde_json::json!([{
                "key": "project",
                "description": "",
                "values": [
                    {"value": "sigma", "count": 1},
                    {"value": "yellow-dog", "count": 1}
                ]
            }])
        );

        let response = app
            .clone()
            .oneshot(put(
                "/api/system/config",
                r#"{"category_labels":["project=missing","project=yellow-dog"],"duplicate_check":{"enabled":false,"rules":[]}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = app.oneshot(get("/api/dashboard")).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let dashboard: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            dashboard["categories"],
            serde_json::json!([{
                "key": "project",
                "description": "",
                "values": [
                    {"value": "missing", "count": 0},
                    {"value": "yellow-dog", "count": 1}
                ]
            }])
        );
        invalidate_dashboard_cache();
    }

    #[tokio::test]
    async fn list_notes_filters_by_multiple_labels() {
        let (app, _ctx, _dir) = test_app().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Prod Tech","content":"C1","labels":[["type","tech"],["env","prod"]]}"#,
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Prod Note","content":"C2","labels":[["type","note"],["env","prod"]]}"#,
            ))
            .await
            .unwrap();

        let resp = app
            .oneshot(get("/api/notes?label=type%3Dtech%26env%3Dprod"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let notes = arr.as_array().expect("response is a JSON array");
        assert_eq!(notes.len(), 1);
        assert_eq!(
            notes[0].get("title").and_then(|v| v.as_str()),
            Some("Prod Tech")
        );
    }

    #[tokio::test]
    async fn list_notes_filters_by_typed_comparison() {
        let (app, ctx, _dir) = test_app().await;
        note_pipelines::define_label_key_with_type(
            &ctx,
            "version",
            "Release version",
            note_core::LabelValueType::Version,
        )
        .await
        .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Old","content":"C1","labels":[["version","1.2.0"]]}"#,
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"New","content":"C2","labels":[["version","1.10.0"]]}"#,
            ))
            .await
            .unwrap();

        let resp = app
            .oneshot(get("/api/notes?label=version%3E%3D1.10.0"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let notes = arr.as_array().expect("response is a JSON array");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].get("title").and_then(|v| v.as_str()), Some("New"));
    }

    #[tokio::test]
    async fn get_note_by_id_returns_note_or_404() {
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Fetch Me","content":"C","labels":[]}"#,
        )
        .await;

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("title").and_then(|v| v.as_str()), Some("Fetch Me"));

        let resp = app.oneshot(get("/api/notes/does-not-exist")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_note_raw_returns_exact_markdown_or_404() {
        let (app, _ctx, _dir) = test_app().await;
        let markdown = "# Raw Markdown\n\n<span style=\"color: #0065ff\">HTML</span>\n";
        let id = save_note_id(
            app.clone(),
            &serde_json::json!({
                "title": "Raw",
                "content": markdown,
                "labels": []
            })
            .to_string(),
        )
        .await;

        for uri in [
            format!("/api/notes/{id}/raw"),
            format!("/notes/{id}/content"),
        ] {
            let resp = app.clone().oneshot(get(&uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(
                resp.headers()
                    .get(axum::http::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok()),
                Some("text/markdown; charset=utf-8")
            );
            assert_eq!(
                resp.headers()
                    .get("x-content-type-options")
                    .and_then(|value| value.to_str().ok()),
                Some("nosniff")
            );
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(&bytes[..], markdown.as_bytes());
        }

        let resp = app
            .oneshot(get("/notes/does-not-exist/content"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn get_note_content_html_returns_styled_embeddable_document() {
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            &serde_json::json!({
                "title": "Embedded",
                "content": "---\ntheme: zdns\n---\n\n# Embedded\n\n| Key | Value |\n| --- | --- |\n| color | `#0065ff` |\n\n![image](./image.png)\n\n<a id=\"raw\"></a>",
                "attachments": [{
                    "id": "image",
                    "path": "./image.png",
                    "mime": "image/png",
                    "content_base64": "iVBORw0KGgo="
                }],
                "labels": []
            })
            .to_string(),
        )
        .await;

        let resp = app
            .clone()
            .oneshot(get(&format!("/notes/{id}/content?type=html")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert!(resp
            .headers()
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("frame-ancestors *")));
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(html.starts_with("<!doctype html>"));
        assert!(html.contains("<style>"));
        assert!(html.contains(".markdown-body table"));
        assert!(html.contains("<h1>Embedded</h1>"));
        assert!(html.contains("<table>"));
        assert!(html.contains(r#"class="dm-code-block""#));
        assert!(html.contains("theme: zdns"));
        assert!(html.contains(r#"class="dm-color-chip""#));
        assert!(html.contains("background-color:#0065ff;"));
        assert!(html.contains(&format!("src=\"/api/notes/{id}/attachments/image.png\"")));
        assert!(html.contains("<a id=\"raw\"></a>"));

        let resp = app
            .oneshot(get(&format!("/notes/{id}/content?type=pdf")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn note_attachments_roundtrip_and_render_as_relative_files() {
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"With attachment","content":"See [meta](./meta.json)","attachments":[{"id":"meta","path":"./meta.json","mime":"application/json","description":"metadata","content":"{\"ok\":true}"}],"labels":[]}"#,
        )
        .await;

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let attachments = json
            .get("attachments")
            .and_then(|v| v.as_array())
            .expect("attachments array");
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0].get("description").and_then(|v| v.as_str()),
            Some("metadata")
        );
        assert!(attachments[0].get("content_base64").is_none());
        assert!(attachments[0].get("content").is_none());

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}/attachments/meta.json")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json")
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], br#"{"ok":true}"#);

        let render_body = format!(
            r#"{{"content":"See [meta](./meta.json)","attachment_base":"/api/notes/{id}/attachments"}}"#
        );
        let resp = app
            .oneshot(post("/api/render", &render_body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let html = resp.into_body().collect().await.unwrap().to_bytes();
        let html = std::str::from_utf8(&html).unwrap();
        assert!(html.contains(&format!(r#"href="/api/notes/{id}/attachments/meta.json""#)));
    }

    #[tokio::test]
    async fn get_note_returns_attachment_metadata_without_reading_files() {
        let (app, ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Proof","content":"See [proof](./proof.txt)","attachments":[{"id":"proof","path":"./proof.txt","mime":"text/plain","description":"proof","content":"evidence"}],"labels":[]}"#,
        )
        .await;
        let note = note_pipelines::get_note(&ctx, &id).await.unwrap().unwrap();
        let key = note.attachments[0]
            .storage
            .as_ref()
            .unwrap()
            .object_key
            .clone();
        ctx.attachments().delete_object(&key).await.unwrap();

        let resp = app.oneshot(get(&format!("/api/notes/{id}"))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["attachments"],
            serde_json::json!([{
                "id": "proof",
                "path": "./proof.txt",
                "mime": "text/plain",
                "description": "proof"
            }])
        );
    }

    #[tokio::test]
    async fn get_note_does_not_read_attachment_content() {
        let dir = tempfile::tempdir().unwrap();
        let storage: Arc<dyn StorageBackend> =
            Arc::new(TursoStorage::open(dir.path().join("t.db")).await.unwrap());
        let attachments = Arc::new(RecordingReadAttachmentStore::new(
            dir.path().join("attachments"),
        ));
        let ctx = Arc::new(Context::new(
            storage,
            Arc::new(StubEmbedder),
            attachments.clone(),
        ));
        let app: Router = notes_router::<Arc<Context>>().with_state(ctx).into();
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Proof","content":"See [proof](./proof.txt)","attachments":[{"id":"proof","path":"./proof.txt","mime":"text/plain","description":"proof","content":"evidence"}],"labels":[]}"#,
        )
        .await;
        assert_eq!(
            attachments.read_calls(),
            0,
            "saving must not read attachments"
        );

        let response = app.oneshot(get(&format!("/api/notes/{id}"))).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            attachments.read_calls(),
            0,
            "GET /api/notes/{{id}} must not read attachment content"
        );
    }

    #[tokio::test]
    async fn binary_attachments_accept_base64_requests_and_download_as_raw_bytes() {
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Binary","content":"![blob](./blob.bin)","attachments":[{"id":"blob","path":"./blob.bin","mime":"application/octet-stream","description":"raw bytes","content_base64":"AJ+Slv8="}],"labels":[]}"#,
        )
        .await;

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let attachment = &json["attachments"][0];
        assert_eq!(
            attachment,
            &serde_json::json!({
                "id": "blob",
                "path": "./blob.bin",
                "mime": "application/octet-stream",
                "description": "raw bytes"
            })
        );
        assert!(attachment.get("content_base64").is_none());
        assert!(attachment.get("content").is_none());

        let update_body = serde_json::json!({
            "expected_revision": 1,
            "title": "Binary updated",
            "content": "![blob](./blob.bin)",
            "attachments": [{
                "id": "blob",
                "path": "./blob.bin",
                "mime": "application/octet-stream",
                "description": "raw bytes",
                "content_base64": "AJ+Slv8="
            }],
            "labels": []
        })
        .to_string();
        let resp = app
            .clone()
            .oneshot(put(&format!("/api/notes/{id}"), &update_body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let attachment = &json["attachments"][0];
        assert_eq!(
            attachment,
            &serde_json::json!({
                "id": "blob",
                "path": "./blob.bin",
                "mime": "application/octet-stream",
                "description": "raw bytes"
            })
        );
        assert!(attachment.get("content_base64").is_none());
        assert!(attachment.get("content").is_none());

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}/attachments/blob.bin")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/octet-stream")
        );
        assert_eq!(
            resp.headers()
                .get("x-content-type-options")
                .and_then(|value| value.to_str().ok()),
            Some("nosniff")
        );
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], &[0, 0x9f, 0x92, 0x96, 0xff]);
    }

    #[tokio::test]
    async fn attachment_download_does_not_read_unrequested_siblings() {
        let (app, ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Two files","content":"C","attachments":[{"id":"good","path":"./good.txt","mime":"text/plain","content":"available"},{"id":"missing","path":"./missing.txt","mime":"text/plain","content":"remove me"}],"labels":[]}"#,
        )
        .await;
        let note = note_pipelines::get_note(&ctx, &id).await.unwrap().unwrap();
        let missing_key = note
            .attachments
            .iter()
            .find(|a| a.id == "missing")
            .unwrap()
            .storage
            .as_ref()
            .unwrap()
            .object_key
            .clone();
        ctx.attachments().delete_object(&missing_key).await.unwrap();

        let response = app
            .oneshot(get(&format!("/api/notes/{id}/attachments/good.txt")))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"available");
    }

    #[tokio::test]
    async fn invalid_or_ambiguous_attachment_content_is_rejected() {
        let (app, _ctx, dir) = test_app().await;
        let invalid = app
            .clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Invalid","content":"C","attachments":[{"id":"blob","path":"./blob.bin","mime":"application/octet-stream","content_base64":"not base64 !!"}],"labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);

        let mismatched = app
            .clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Mismatch","content":"C","attachments":[{"id":"blob","path":"./blob.bin","mime":"application/octet-stream","content":"abc","content_base64":"eHl6"}],"labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(mismatched.status(), StatusCode::BAD_REQUEST);

        let resp = app.oneshot(get("/api/notes/count")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let count: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(count["total"], 0);
        assert!(!dir.path().join("attachments").exists());
    }

    #[tokio::test]
    async fn update_note_by_id_replaces_note_or_404() {
        let (app, _ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Old","content":"Old content","labels":[]}"#,
        )
        .await;

        let resp = app
            .clone()
            .oneshot(put(
                &format!("/api/notes/{id}"),
                r#"{"expected_revision":1,"title":"New","content":"New content","labels":[["topic","rust"]]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("title").and_then(|v| v.as_str()), Some("New"));

        let stale = app
            .clone()
            .oneshot(put(
                &format!("/api/notes/{id}"),
                r#"{"expected_revision":1,"title":"Stale","content":"stale","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        let body: serde_json::Value =
            serde_json::from_slice(&stale.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["code"], "stale_revision");
        assert_eq!(body["details"]["note_id"], id);
        assert_eq!(body["details"]["expected_revision"], 1);
        assert_eq!(body["details"]["current_revision"], 2);
        assert_eq!(body["retryable"], false);

        let missing_revision = app
            .clone()
            .oneshot(put(
                &format!("/api/notes/{id}"),
                r#"{"title":"Unsafe","content":"unsafe","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(missing_revision.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_slice(
            &missing_revision
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(body["code"], "expected_revision_required");

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json.get("title").and_then(|v| v.as_str()), Some("New"));

        let resp = app
            .oneshot(put(
                "/api/notes/nope",
                r#"{"expected_revision":1,"title":"New","content":"New content","labels":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["code"], "not_found");
        assert_eq!(body["details"]["note_id"], "nope");
    }

    #[tokio::test]
    async fn delete_note_by_id_lists_deleted_note_in_trash_or_404() {
        let (app, ctx, _dir) = test_app().await;
        let id = save_note_id(
            app.clone(),
            r#"{"title":"Delete Me","content":"C","attachments":[{"id":"proof","path":"./proof.txt","mime":"text/plain","description":"proof","content":"keep me"}],"labels":[["status","deleted"]]}"#,
        )
        .await;
        let note = note_pipelines::get_note(&ctx, &id).await.unwrap().unwrap();
        let key = note.attachments[0]
            .storage
            .as_ref()
            .unwrap()
            .object_key
            .clone();

        let missing_revision = app
            .clone()
            .oneshot(delete(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(missing_revision.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value = serde_json::from_slice(
            &missing_revision
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes(),
        )
        .unwrap();
        assert_eq!(body["code"], "expected_revision_required");

        let resp = app
            .clone()
            .oneshot(delete(&format!("/api/notes/{id}?expected_revision=1")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let resp = app.clone().oneshot(get("/api/notes")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let notes: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(notes.as_array().unwrap().len(), 0);

        let resp = app.clone().oneshot(get("/api/notes/count")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let count: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(count["total"], 0);

        let bytes = ctx.attachments().read_object(&key).await.unwrap();
        assert_eq!(bytes, b"keep me");

        let resp = app.clone().oneshot(get("/api/trash")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let deleted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let deleted = deleted.as_array().unwrap();
        assert_eq!(deleted.len(), 1);
        assert_eq!(deleted[0]["id"], id);
        assert_eq!(deleted[0]["title"], "Delete Me");
        assert_eq!(deleted[0]["labels"][0][0], "status");
        assert!(deleted[0]["deleted_at"].as_i64().is_some());

        let resp = app
            .clone()
            .oneshot(delete(&format!("/api/notes/{id}?expected_revision=2")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let resp = app
            .clone()
            .oneshot(post(
                "/api/trash/restore",
                &format!(r#"{{"notes":[{{"id":"{id}","expected_revision":2}}]}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = app
            .clone()
            .oneshot(get(&format!("/api/notes/{id}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app.clone().oneshot(get("/api/trash")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let deleted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(deleted.as_array().unwrap().is_empty());
        let resp = app
            .clone()
            .oneshot(post(
                "/api/trash/restore",
                &format!(r#"{{"notes":[{{"id":"{id}","expected_revision":3}}]}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = app
            .clone()
            .oneshot(delete(&format!("/api/notes/{id}?expected_revision=3")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let resp = app
            .clone()
            .oneshot(delete(&format!("/api/trash/{id}?expected_revision=4")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert!(ctx.attachments().read_object(&key).await.is_err());

        let resp = app.clone().oneshot(get("/api/trash")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let deleted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(deleted.as_array().unwrap().is_empty());

        let resp = app
            .clone()
            .oneshot(delete(&format!("/api/trash/{id}?expected_revision=4")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let resp = app
            .oneshot(delete("/api/notes/nope?expected_revision=1"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn batch_restore_is_atomic_and_requeues_embeddings() {
        let (app, ctx, storage, _dir) = test_app_with_backend().await;
        let first = save_note_id(
            app.clone(),
            r#"{"title":"First","content":"First content","labels":[]}"#,
        )
        .await;
        let second = save_note_id(
            app.clone(),
            r#"{"title":"Second","content":"Second content","labels":[]}"#,
        )
        .await;
        for id in [&first, &second] {
            let resp = app
                .clone()
                .oneshot(delete(&format!("/api/notes/{id}?expected_revision=1")))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        }

        let resp = app
            .clone()
            .oneshot(post("/api/trash/restore", r#"{"notes":[]}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = app
            .clone()
            .oneshot(post(
                "/api/trash/restore",
                &format!(r#"{{"notes":[{{"id":"{first}","expected_revision":2}},{{"id":"missing","expected_revision":1}}]}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(note_pipelines::get_note(&ctx, &first)
            .await
            .unwrap()
            .is_none());

        let resp = app
            .clone()
            .oneshot(post(
                "/api/trash/restore",
                &format!(r#"{{"notes":[{{"id":"{first}","expected_revision":2}},{{"id":"{second}","expected_revision":2}},{{"id":"{first}","expected_revision":2}}]}}"#),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let resp = app.clone().oneshot(get("/api/notes/count")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let count: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(count["total"], 2);
        let resp = app.oneshot(get("/api/trash")).await.unwrap();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let deleted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(deleted.as_array().unwrap().is_empty());

        let transaction = storage.begin(TransactionMode::Immediate).await.unwrap();
        let jobs = transaction
            .claim_pending_embedding_jobs(10, 3000)
            .await
            .unwrap();
        transaction.commit().await.unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().any(|job| job.note_id == first));
        assert!(jobs.iter().any(|job| job.note_id == second));
    }

    #[tokio::test]
    async fn search_returns_200_json_array() {
        let (app, ctx, _dir) = test_app().await;
        // Seed a note, then search for it. Router is Clone, so clone for the first request since
        // oneshot consumes the service.
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Find","content":"unique text","labels":[["topic","search"]]}"#,
            ))
            .await
            .unwrap();
        note_pipelines::drain_embedding_jobs(&ctx, 10)
            .await
            .unwrap();
        let resp = app
            .oneshot(post(
                "/api/notes/search",
                r#"{"query":"unique text","limit":5}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        // The StubEmbedder is deterministic and the query equals the seeded content, so the seeded
        // note must be found — assert a real hit so the seed step is load-bearing, not decorative.
        let hits = arr.as_array().expect("response is a JSON array");
        let hit = hits
            .iter()
            .find(|result| result["title"] == "Find")
            .unwrap_or_else(|| panic!("expected the seeded note in results, got {arr}"));
        assert!(hit["revision"]
            .as_i64()
            .is_some_and(|revision| revision > 0));
        assert_eq!(hit["labels"], serde_json::json!([["topic", "search"]]));
        assert!(hit["created_at"].as_i64().is_some());
        assert!(hit["updated_at"].as_i64().is_some());
        assert!(hit["score"].as_f64().is_some_and(f64::is_finite));
    }

    #[tokio::test]
    async fn search_uses_saved_minimum_score() {
        let (app, ctx, storage, _dir) = test_app_with_backend().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Threshold marker","content":"unrelated body","labels":[]}"#,
            ))
            .await
            .unwrap();
        note_pipelines::drain_embedding_jobs(&ctx, 10)
            .await
            .unwrap();

        let response = app
            .clone()
            .oneshot(post(
                "/api/notes/search",
                r#"{"query":"Threshold marker","limit":5}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let results: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let score = results[0]["score"].as_f64().unwrap() as f32;
        {
            let session = storage.session().await.unwrap();
            let mut config = session.get_system_config().await.unwrap();
            config.search.minimum_score = f32::from_bits(score.to_bits() + 1);
            session.set_system_config(&config).await.unwrap();
        }

        let response = app
            .oneshot(post(
                "/api/notes/search",
                r#"{"query":"Threshold marker","limit":5}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let results: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(results, serde_json::json!([]));
    }

    #[tokio::test]
    async fn search_prefers_a_title_match_over_an_exact_content_match() {
        let (app, ctx, _dir) = test_app().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Needle handbook","content":"Alpha unrelated body","labels":[]}"#,
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Other handbook","content":"Needle","labels":[]}"#,
            ))
            .await
            .unwrap();
        note_pipelines::drain_embedding_jobs(&ctx, 10)
            .await
            .unwrap();
        let response = app
            .oneshot(post("/api/notes/search", r#"{"query":"Needle","limit":1}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let results: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(results[0]["title"], "Needle handbook");
    }

    #[tokio::test]
    async fn search_treats_malformed_fts_syntax_as_literal_title_text() {
        let (app, _ctx, _dir) = test_app().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Foo reference","content":"unrelated body","labels":[]}"#,
            ))
            .await
            .unwrap();

        let response = app
            .oneshot(post("/api/notes/search", r#"{"query":"foo:","limit":5}"#))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let results: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            results
                .as_array()
                .unwrap()
                .iter()
                .any(|result| result["title"] == "Foo reference"),
            "expected literal title hit, got {results}"
        );
    }

    #[tokio::test]
    async fn search_filters_by_label() {
        let (app, ctx, _dir) = test_app().await;
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Rust","content":"shared searchable content","labels":[["topic","rust"]]}"#,
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Ops","content":"shared searchable content","labels":[["topic","ops"]]}"#,
            ))
            .await
            .unwrap();
        note_pipelines::drain_embedding_jobs(&ctx, 10)
            .await
            .unwrap();

        let resp = app
            .oneshot(post(
                "/api/notes/search",
                r#"{"query":"shared searchable content","limit":5,"label":"topic=rust"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let hits = arr.as_array().expect("response is a JSON array");
        assert!(
            hits.iter()
                .any(|r| r.get("title").and_then(|v| v.as_str()) == Some("Rust")),
            "expected Rust in filtered results, got {arr}"
        );
        assert!(
            !hits
                .iter()
                .any(|r| r.get("title").and_then(|v| v.as_str()) == Some("Ops")),
            "expected Ops to be filtered out, got {arr}"
        );
    }

    #[tokio::test]
    async fn search_filters_by_typed_comparison() {
        let (app, ctx, _dir) = test_app().await;
        note_pipelines::define_label_key_with_type(
            &ctx,
            "priority",
            "Priority score",
            note_core::LabelValueType::Number,
        )
        .await
        .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"Low","content":"shared searchable content","labels":[["priority","2"]]}"#,
            ))
            .await
            .unwrap();
        app.clone()
            .oneshot(post(
                "/api/notes",
                r#"{"title":"High","content":"shared searchable content","labels":[["priority","10"]]}"#,
            ))
            .await
            .unwrap();
        note_pipelines::drain_embedding_jobs(&ctx, 10)
            .await
            .unwrap();

        let resp = app
            .oneshot(post(
                "/api/notes/search",
                r#"{"query":"shared searchable content","limit":5,"label":"priority>5"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let arr: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let hits = arr.as_array().expect("response is a JSON array");
        assert!(
            hits.iter()
                .any(|r| r.get("title").and_then(|v| v.as_str()) == Some("High")),
            "expected High in filtered results, got {arr}"
        );
        assert!(
            !hits
                .iter()
                .any(|r| r.get("title").and_then(|v| v.as_str()) == Some("Low")),
            "expected Low to be filtered out, got {arr}"
        );
    }
}
