use gloo_net::http::{Request, Response};
use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize};
use serde_json::Value;

use super::NoteListDto;
use crate::state::NoteSummary;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NoteScope {
    #[default]
    All,
    Unfiled,
    Directory {
        id: String,
        recursive: bool,
    },
}

impl NoteScope {
    pub fn from_query(
        scope: Option<&str>,
        directory_id: Option<String>,
        recursive: Option<&str>,
    ) -> Option<Self> {
        match (scope, directory_id, recursive) {
            (None | Some("all"), None, None) => Some(Self::All),
            (Some("unfiled"), None, None) => Some(Self::Unfiled),
            (Some("directory"), Some(id), None | Some("true" | "false")) if !id.is_empty() => {
                Some(Self::Directory {
                    id,
                    recursive: recursive == Some("true"),
                })
            }
            _ => None,
        }
    }

    pub fn query_fields(&self) -> (Option<&str>, Option<&str>, Option<bool>) {
        match self {
            Self::All => (None, None, None),
            Self::Unfiled => (Some("unfiled"), None, None),
            Self::Directory { id, recursive } => {
                (Some("directory"), Some(id), recursive.then_some(true))
            }
        }
    }

    pub fn directory_id(&self) -> Option<&str> {
        match self {
            Self::Directory { id, .. } => Some(id),
            _ => None,
        }
    }

    pub(super) fn apply_to_query(&self, params: &mut Vec<String>) {
        let (scope, id, recursive) = self.query_fields();
        if let Some(scope) = scope {
            params.push(format!("scope={scope}"));
        }
        if let Some(id) = id {
            params.push(format!("directory_id={}", urlencoding::encode(id)));
        }
        if let Some(recursive) = recursive {
            params.push(format!("recursive={recursive}"));
        }
    }

    pub(super) fn apply_to_body(&self, body: &mut Value) {
        let (scope, id, recursive) = self.query_fields();
        if let Some(scope) = scope {
            body["scope"] = Value::from(scope);
        }
        if let Some(id) = id {
            body["directory_id"] = Value::from(id);
        }
        if let Some(recursive) = recursive {
            body["recursive"] = Value::from(recursive);
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct NoteLocation {
    pub directory_id: Option<String>,
    #[serde(default)]
    pub placement_revision: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DirectoryCrumb {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Directory {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub description: String,
    pub revision: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DirectoryPage {
    pub directories: Vec<Directory>,
    pub total: usize,
    pub root_directory_id: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DirectoryOverview {
    pub directory: Directory,
    pub breadcrumbs: Vec<DirectoryCrumb>,
    pub directories: Vec<Directory>,
    pub directory_total: usize,
    #[serde(deserialize_with = "deserialize_note_summaries")]
    pub notes: Vec<NoteSummary>,
    pub active_note_count: usize,
    pub trashed_note_count: usize,
    pub root_directory_id: String,
}

fn deserialize_note_summaries<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Vec<NoteSummary>, D::Error> {
    Ok(Vec::<NoteListDto>::deserialize(decoder)?
        .into_iter()
        .map(NoteSummary::from)
        .collect())
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct DirectoryError {
    #[serde(default)]
    code: String,
    message: String,
    #[serde(default)]
    details: Value,
}

impl DirectoryError {
    fn transport(error: impl ToString) -> Self {
        Self {
            code: String::new(),
            message: error.to_string(),
            details: Value::Null,
        }
    }

    pub fn is_stale(&self) -> bool {
        matches!(
            self.code.as_str(),
            "stale_directory_revision" | "stale_placement_revision"
        )
    }
}

impl std::fmt::Display for DirectoryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

async fn checked(response: Response) -> Result<Response, DirectoryError> {
    if response.ok() {
        return Ok(response);
    }
    let status = response.status();
    Err(response.json().await.unwrap_or_else(|_| {
        DirectoryError::transport(format!("Directory request failed (HTTP {status})."))
    }))
}

async fn decode<T: DeserializeOwned>(response: Response) -> Result<T, DirectoryError> {
    checked(response)
        .await?
        .json()
        .await
        .map_err(DirectoryError::transport)
}

pub const DIRECTORY_PAGE_SIZE: usize = 20;

pub async fn list_directories(
    parent_id: Option<&str>,
    offset: usize,
) -> Result<DirectoryPage, DirectoryError> {
    let mut url = format!("/api/directories?limit={DIRECTORY_PAGE_SIZE}&offset={offset}");
    if let Some(parent_id) = parent_id {
        url.push_str(&format!("&parent_id={}", urlencoding::encode(parent_id)));
    }
    decode(
        Request::get(&url)
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
}

pub async fn get_directory(
    id: &str,
    directory_offset: usize,
    note_limit: usize,
    note_offset: usize,
) -> Result<DirectoryOverview, DirectoryError> {
    let url = format!(
        "/api/directories/{}?directory_limit={DIRECTORY_PAGE_SIZE}&directory_offset={directory_offset}&note_limit={note_limit}&note_offset={note_offset}",
        urlencoding::encode(id)
    );
    decode(
        Request::get(&url)
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
}

pub async fn create_directory(
    parent_id: Option<&str>,
    name: &str,
    description: &str,
) -> Result<Directory, DirectoryError> {
    let mut body = serde_json::json!({"name": name, "description": description});
    if let Some(parent_id) = parent_id {
        body["parent_id"] = Value::from(parent_id);
    }
    decode(
        Request::post("/api/directories")
            .json(&body)
            .map_err(DirectoryError::transport)?
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
}

pub async fn edit_directory(
    directory: &Directory,
    name: &str,
    description: &str,
) -> Result<Directory, DirectoryError> {
    patch_directory(
        directory,
        serde_json::json!({"name": name, "description": description}),
    )
    .await
}

pub async fn move_directory(
    directory: &Directory,
    parent_id: &str,
) -> Result<Directory, DirectoryError> {
    patch_directory(directory, serde_json::json!({"parent_id": parent_id})).await
}

async fn patch_directory(
    directory: &Directory,
    mut body: Value,
) -> Result<Directory, DirectoryError> {
    body["expected_revision"] = Value::from(directory.revision);
    let url = format!("/api/directories/{}", urlencoding::encode(&directory.id));
    decode(
        Request::patch(&url)
            .json(&body)
            .map_err(DirectoryError::transport)?
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
}

pub async fn delete_directory(directory: &Directory) -> Result<(), DirectoryError> {
    let url = format!(
        "/api/directories/{}?expected_revision={}",
        urlencoding::encode(&directory.id),
        directory.revision
    );
    checked(
        Request::delete(&url)
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
    .map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MoveNoteEntry {
    pub note_id: String,
    pub expected_placement_revision: i64,
}

pub async fn move_notes(
    directory_id: &str,
    entries: &[MoveNoteEntry],
) -> Result<(), DirectoryError> {
    let body = serde_json::json!({"directory_id": directory_id, "entries": entries});
    checked(
        Request::post("/api/notes/move")
            .json(&body)
            .map_err(DirectoryError::transport)?
            .send()
            .await
            .map_err(DirectoryError::transport)?,
    )
    .await
    .map(|_| ())
}
