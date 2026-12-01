use note_core::{Directory, DirectoryBreadcrumb, DirectoryScope, NoteLocation};
use note_pipelines::{parse_directory_scope, DirectoryError};
use rmcp::ErrorData;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::server::NoteSummaryResponse;

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DirectoryScopeRequest {
    /// Use all (default), unfiled, or directory as the note scope.
    pub scope: Option<String>,
    /// Required when scope is directory.
    pub directory_id: Option<String>,
    /// Include descendants when scope is directory. Defaults to false.
    pub recursive: Option<bool>,
}

impl DirectoryScopeRequest {
    pub(crate) fn parse(&self) -> Result<DirectoryScope, ErrorData> {
        parse_directory_scope(
            self.scope.as_deref(),
            self.directory_id.clone(),
            self.recursive,
        )
        .map_err(|error| directory_error_data(&error))
    }
}

pub(crate) fn directory_error_data(error: &DirectoryError) -> ErrorData {
    let message = error.to_string();
    let data = Some(serde_json::json!({
        "code": error.code(),
        "message": message,
        "details": error.details(),
    }));
    match error.status() {
        400 => ErrorData::invalid_params(message, data),
        404 => ErrorData::resource_not_found(message, data),
        409 => ErrorData::invalid_request(message, data),
        _ => ErrorData::internal_error("directory operation failed", data),
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct NoteLocationSchema {
    pub directory_id: String,
    /// Revision for directory moves, independent of the note content revision.
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

impl From<NoteLocation> for NoteLocationSchema {
    fn from(location: NoteLocation) -> Self {
        Self {
            directory_id: location.directory_id,
            placement_revision: location.placement_revision,
            placement_updated_at: location.placement_updated_at,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DirectoryBreadcrumbSchema {
    pub id: String,
    pub name: String,
}

impl From<DirectoryBreadcrumb> for DirectoryBreadcrumbSchema {
    fn from(breadcrumb: DirectoryBreadcrumb) -> Self {
        Self {
            id: breadcrumb.id,
            name: breadcrumb.name,
        }
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DirectorySchema {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    /// Markdown directory description.
    pub description: String,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl From<Directory> for DirectorySchema {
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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListDirectoriesRequest {
    /// Parent directory ID. Omit to list top-level directories.
    pub parent_id: Option<String>,
    /// Defaults to 20.
    #[schemars(range(min = 0, max = 1000))]
    pub limit: Option<i64>,
    #[schemars(range(min = 0))]
    pub offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ListDirectoriesResponse {
    pub directories: Vec<DirectorySchema>,
    pub total: usize,
    pub root_directory_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetDirectoryRequest {
    pub id: String,
    /// Maximum direct child directories. Defaults to 20.
    #[schemars(range(min = 0, max = 1000))]
    pub directory_limit: Option<i64>,
    #[schemars(range(min = 0))]
    pub directory_offset: Option<i64>,
    /// Maximum direct note summaries. Defaults to 10.
    #[schemars(range(min = 0, max = 1000))]
    pub note_limit: Option<i64>,
    #[schemars(range(min = 0))]
    pub note_offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct GetDirectoryResponse {
    pub directory: DirectorySchema,
    pub breadcrumbs: Vec<DirectoryBreadcrumbSchema>,
    pub directories: Vec<DirectorySchema>,
    pub directory_total: usize,
    pub notes: Vec<NoteSummaryResponse>,
    pub active_note_count: usize,
    pub trashed_note_count: usize,
    pub root_directory_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateDirectoryRequest {
    /// Parent directory ID. Omit to create at the top level.
    pub parent_id: Option<String>,
    #[schemars(length(min = 1, max = 128))]
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchDirectoryRequest {
    pub id: String,
    #[schemars(range(min = 1))]
    pub expected_revision: i64,
    #[schemars(length(min = 1, max = 128))]
    pub name: Option<String>,
    /// Omit to preserve the description. An empty string clears it.
    pub description: Option<String>,
    /// The new parent ID. Use the explicit root ID to move to the top level.
    pub parent_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeleteDirectoryRequest {
    pub id: String,
    #[schemars(range(min = 1))]
    pub expected_revision: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct DeleteDirectoryResponse {
    pub deleted: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveNotesRequest {
    /// Destination directory. Use the root ID to unfile notes.
    pub directory_id: String,
    #[schemars(length(min = 1, max = 100))]
    pub entries: Vec<MoveNoteRequestEntry>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveNoteRequestEntry {
    pub note_id: String,
    #[schemars(range(min = 0))]
    pub expected_placement_revision: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MoveNoteResponseEntry {
    pub note_id: String,
    #[serde(flatten)]
    pub location: NoteLocationSchema,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MoveNotesResponse {
    pub entries: Vec<MoveNoteResponseEntry>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CountNotesRequest {
    /// Optional label selector with the same syntax as list_notes.
    pub label: Option<String>,
    #[serde(flatten)]
    pub directory_scope: DirectoryScopeRequest,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CountNotesResponse {
    pub total: usize,
}
