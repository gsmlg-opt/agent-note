use axum::{
    extract::{
        rejection::{JsonRejection, QueryRejection},
        FromRef, Path, Query, State,
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use note_core::{Directory, DirectoryBreadcrumb, NoteLocation};
use note_pipelines::{
    create_directory, delete_directory, get_directory, list_directories, move_notes,
    patch_directory, Context, CreateDirectoryInput, DirectoryError, DirectoryOverviewOptions,
    MoveNoteEntry, PatchDirectoryInput,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use utoipa::{IntoParams, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::notes_api::NoteListDto;

#[derive(Serialize, ToSchema)]
pub(crate) struct DirectoryApiError {
    code: String,
    message: String,
    #[schema(example = json!({}))]
    details: Value,
    #[serde(skip)]
    #[schema(ignore)]
    status: StatusCode,
}

impl DirectoryApiError {
    pub(crate) fn invalid_request(message: &str) -> Self {
        Self {
            code: "invalid_directory_request".into(),
            message: message.into(),
            details: json!({}),
            status: StatusCode::BAD_REQUEST,
        }
    }
}

impl From<&DirectoryError> for DirectoryApiError {
    fn from(error: &DirectoryError) -> Self {
        Self {
            code: error.code().into(),
            message: error.to_string(),
            details: error.details(),
            status: StatusCode::from_u16(error.status())
                .expect("directory errors use valid HTTP status codes"),
        }
    }
}

impl From<anyhow::Error> for DirectoryApiError {
    fn from(error: anyhow::Error) -> Self {
        if let Some(error) = error
            .chain()
            .next()
            .and_then(|error| error.downcast_ref::<DirectoryError>())
        {
            return error.into();
        }
        eprintln!("directory operation failed: {error:?}");
        Self {
            code: "storage_failure".into(),
            message: "directory storage operation failed".into(),
            details: json!({}),
            status: StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for DirectoryApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self)).into_response()
    }
}

#[derive(Serialize, ToSchema)]
struct DirectoryDto {
    id: String,
    parent_id: Option<String>,
    name: String,
    description: String,
    revision: i64,
    created_at: i64,
    updated_at: i64,
}

impl From<Directory> for DirectoryDto {
    fn from(directory: Directory) -> Self {
        Self {
            id: directory.id,
            parent_id: directory.parent_id,
            name: directory.name,
            description: directory.description,
            revision: directory.revision,
            created_at: directory.created_at,
            updated_at: directory.updated_at,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub(crate) struct DirectoryBreadcrumbDto {
    id: String,
    name: String,
}

impl From<DirectoryBreadcrumb> for DirectoryBreadcrumbDto {
    fn from(breadcrumb: DirectoryBreadcrumb) -> Self {
        Self {
            id: breadcrumb.id,
            name: breadcrumb.name,
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DirectoryListQuery {
    /// Defaults to the system root.
    parent_id: Option<String>,
    #[param(default = 20, minimum = 0, maximum = 1000)]
    limit: Option<i64>,
    #[param(default = 0, minimum = 0)]
    offset: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct DirectoryListDto {
    directories: Vec<DirectoryDto>,
    total: usize,
    root_directory_id: String,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DirectoryOverviewQuery {
    #[param(default = 20, minimum = 0, maximum = 1000)]
    directory_limit: Option<i64>,
    #[param(default = 0, minimum = 0)]
    directory_offset: Option<i64>,
    #[param(default = 10, minimum = 0, maximum = 1000)]
    note_limit: Option<i64>,
    #[param(default = 0, minimum = 0)]
    note_offset: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct DirectoryOverviewDto {
    directory: DirectoryDto,
    breadcrumbs: Vec<DirectoryBreadcrumbDto>,
    directories: Vec<DirectoryDto>,
    directory_total: usize,
    notes: Vec<NoteListDto>,
    active_note_count: usize,
    trashed_note_count: usize,
    root_directory_id: String,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct CreateDirectoryRequest {
    /// Omit to create at the system root.
    parent_id: Option<String>,
    #[schema(min_length = 1, max_length = 128)]
    name: String,
    /// Markdown description.
    description: Option<String>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PatchDirectoryRequest {
    #[schema(minimum = 1)]
    expected_revision: i64,
    #[schema(min_length = 1, max_length = 128)]
    name: Option<String>,
    /// Omit to preserve the description, or pass an empty string to clear it.
    description: Option<String>,
    /// The destination parent ID. Use the explicit root ID to move to the top level.
    parent_id: Option<String>,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct DeleteDirectoryQuery {
    #[param(minimum = 1)]
    expected_revision: i64,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct MoveNotesRequest {
    directory_id: String,
    #[schema(min_items = 1, max_items = 100)]
    entries: Vec<MoveNoteRequestEntry>,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct MoveNoteRequestEntry {
    note_id: String,
    #[schema(minimum = 0)]
    expected_placement_revision: i64,
}

#[derive(Serialize, ToSchema)]
struct MovedNoteDto {
    note_id: String,
    directory_id: String,
    placement_revision: i64,
    placement_updated_at: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct MoveNotesResponse {
    entries: Vec<MovedNoteDto>,
}

fn directory_query<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, DirectoryApiError> {
    query
        .map(|Query(value)| value)
        .map_err(|_| DirectoryApiError::invalid_request("Invalid directory query parameters"))
}

fn directory_json<T>(json: Result<Json<T>, JsonRejection>) -> Result<T, DirectoryApiError> {
    json.map(|Json(value)| value)
        .map_err(|_| DirectoryApiError::invalid_request("Invalid directory JSON request body"))
}

#[utoipa::path(
    get, path = "/api/directories", tag = "directories",
    params(DirectoryListQuery),
    responses(
        (status = 200, description = "Page of direct child directories", body = DirectoryListDto),
        (status = 400, description = "Invalid query", body = DirectoryApiError),
        (status = 404, description = "Parent directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn list_directories_handler(
    State(ctx): State<Arc<Context>>,
    query: Result<Query<DirectoryListQuery>, QueryRejection>,
) -> Result<Json<DirectoryListDto>, DirectoryApiError> {
    let query = directory_query(query)?;
    let result = list_directories(&ctx, query.parent_id, query.limit, query.offset).await?;
    Ok(Json(DirectoryListDto {
        directories: result.directories.into_iter().map(Into::into).collect(),
        total: result.total,
        root_directory_id: result.root_directory_id.into(),
    }))
}

#[utoipa::path(
    get, path = "/api/directories/{id}", tag = "directories",
    params(("id" = String, Path, description = "Directory ID"), DirectoryOverviewQuery),
    responses(
        (status = 200, description = "Directory and independently paginated direct contents", body = DirectoryOverviewDto),
        (status = 400, description = "Invalid query", body = DirectoryApiError),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn get_directory_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    query: Result<Query<DirectoryOverviewQuery>, QueryRejection>,
) -> Result<Json<DirectoryOverviewDto>, DirectoryApiError> {
    let query = directory_query(query)?;
    let result = get_directory(
        &ctx,
        &id,
        DirectoryOverviewOptions {
            directory_limit: query.directory_limit,
            directory_offset: query.directory_offset,
            note_limit: query.note_limit,
            note_offset: query.note_offset,
        },
    )
    .await?;
    Ok(Json(DirectoryOverviewDto {
        directory: result.directory.into(),
        breadcrumbs: result.breadcrumbs.into_iter().map(Into::into).collect(),
        directories: result.directories.into_iter().map(Into::into).collect(),
        directory_total: result.directory_total,
        notes: result.notes.into_iter().map(Into::into).collect(),
        active_note_count: result.active_note_count,
        trashed_note_count: result.trashed_note_count,
        root_directory_id: result.root_directory_id.into(),
    }))
}

#[utoipa::path(
    post, path = "/api/directories", tag = "directories",
    request_body = CreateDirectoryRequest,
    responses(
        (status = 201, description = "Directory created", body = DirectoryDto),
        (status = 400, description = "Invalid request", body = DirectoryApiError),
        (status = 404, description = "Parent directory not found", body = DirectoryApiError),
        (status = 409, description = "Sibling name conflict or depth limit", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn create_directory_handler(
    State(ctx): State<Arc<Context>>,
    request: Result<Json<CreateDirectoryRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<DirectoryDto>), DirectoryApiError> {
    let request = directory_json(request)?;
    let directory = create_directory(
        &ctx,
        CreateDirectoryInput {
            parent_id: request.parent_id,
            name: request.name,
            description: request.description,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(directory.into())))
}

#[utoipa::path(
    patch, path = "/api/directories/{id}", tag = "directories",
    params(("id" = String, Path, description = "Directory ID")),
    request_body = PatchDirectoryRequest,
    responses(
        (status = 200, description = "Directory updated", body = DirectoryDto),
        (status = 400, description = "Invalid request", body = DirectoryApiError),
        (status = 404, description = "Directory or parent not found", body = DirectoryApiError),
        (status = 409, description = "Directory mutation conflict", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn patch_directory_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    request: Result<Json<PatchDirectoryRequest>, JsonRejection>,
) -> Result<Json<DirectoryDto>, DirectoryApiError> {
    let request = directory_json(request)?;
    let directory = patch_directory(
        &ctx,
        &id,
        PatchDirectoryInput {
            expected_revision: request.expected_revision,
            name: request.name,
            description: request.description,
            parent_id: request.parent_id,
        },
    )
    .await?;
    Ok(Json(directory.into()))
}

#[utoipa::path(
    delete, path = "/api/directories/{id}", tag = "directories",
    params(("id" = String, Path, description = "Directory ID"), DeleteDirectoryQuery),
    responses(
        (status = 204, description = "Empty directory deleted"),
        (status = 400, description = "Invalid revision", body = DirectoryApiError),
        (status = 404, description = "Directory not found", body = DirectoryApiError),
        (status = 409, description = "Directory mutation conflict", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn delete_directory_handler(
    State(ctx): State<Arc<Context>>,
    Path(id): Path<String>,
    query: Result<Query<DeleteDirectoryQuery>, QueryRejection>,
) -> Result<StatusCode, DirectoryApiError> {
    delete_directory(&ctx, &id, directory_query(query)?.expected_revision).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[utoipa::path(
    post, path = "/api/notes/move", tag = "directories",
    request_body = MoveNotesRequest,
    responses(
        (status = 200, description = "Note placements after the atomic move", body = MoveNotesResponse),
        (status = 400, description = "Invalid batch or revisions", body = DirectoryApiError),
        (status = 404, description = "Note or directory not found", body = DirectoryApiError),
        (status = 409, description = "Stale placement revision", body = DirectoryApiError),
        (status = 500, description = "Server error", body = DirectoryApiError)
    )
)]
async fn move_notes_handler(
    State(ctx): State<Arc<Context>>,
    request: Result<Json<MoveNotesRequest>, JsonRejection>,
) -> Result<Json<MoveNotesResponse>, DirectoryApiError> {
    let request = directory_json(request)?;
    let entries = request
        .entries
        .into_iter()
        .map(|entry| MoveNoteEntry {
            note_id: entry.note_id,
            expected_placement_revision: entry.expected_placement_revision,
        })
        .collect();
    let entries = move_notes(&ctx, &request.directory_id, entries)
        .await?
        .into_iter()
        .map(|entry| {
            let NoteLocation {
                directory_id,
                placement_revision,
                placement_updated_at,
            } = entry.location;
            MovedNoteDto {
                note_id: entry.note_id,
                directory_id,
                placement_revision,
                placement_updated_at,
            }
        })
        .collect();
    Ok(Json(MoveNotesResponse { entries }))
}

pub(crate) fn router<S>() -> OpenApiRouter<S>
where
    S: Clone + Send + Sync + 'static,
    Arc<Context>: FromRef<S>,
{
    OpenApiRouter::new()
        .routes(routes!(list_directories_handler, create_directory_handler))
        .routes(routes!(
            get_directory_handler,
            patch_directory_handler,
            delete_directory_handler
        ))
        .routes(routes!(move_notes_handler))
}
