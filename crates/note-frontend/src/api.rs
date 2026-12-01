use crate::state::{
    AttachmentContent, DeletedNoteSummary, LabelFilter, LabelKey, NoteAttachment, NoteSummary,
    SearchResultSummary, SystemConfig, SystemInfo,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use gloo_net::http::{Request, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

use crate::export::{PdfExportError, PdfExportRequest};

mod directories;
pub use directories::*;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct ExportCapabilities {
    pub markdown: bool,
    pub pdf: bool,
}

fn decode_export_capabilities(body: &str) -> Result<ExportCapabilities, serde_json::Error> {
    serde_json::from_str(body)
}

pub async fn get_export_capabilities(
    signal: Option<&web_sys::AbortSignal>,
) -> Result<ExportCapabilities, String> {
    let response = Request::get("/api/export/capabilities")
        .abort_signal(signal)
        .send()
        .await
        .map_err(|_| "PDF availability could not be loaded.".to_string())?;
    if !response.ok() {
        return Err("PDF availability could not be loaded.".to_string());
    }
    let body = response
        .text()
        .await
        .map_err(|_| "PDF availability could not be loaded.".to_string())?;
    decode_export_capabilities(&body)
        .map_err(|_| "PDF availability could not be loaded.".to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PdfExportResponse {
    pub bytes: Vec<u8>,
    pub revision_header: Option<String>,
    pub content_type: Option<String>,
}

fn pdf_export_url(note_id: &str, revision: i64) -> String {
    format!(
        "/api/notes/{}/export/pdf?expected_revision={revision}",
        urlencoding::encode(note_id)
    )
}

pub async fn get_pdf_export(
    request: &PdfExportRequest,
    signal: Option<&web_sys::AbortSignal>,
) -> Result<PdfExportResponse, PdfExportError> {
    let response = Request::get(&pdf_export_url(&request.note_id, request.revision))
        .abort_signal(signal)
        .send()
        .await
        .map_err(|_| PdfExportError::transport())?;
    if !response.ok() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(PdfExportError::from_payload(status, &body));
    }
    let revision_header = response.headers().get("x-note-revision");
    let content_type = response.headers().get("content-type");
    let bytes = response
        .binary()
        .await
        .map_err(|_| PdfExportError::transport())?;
    Ok(PdfExportResponse {
        bytes,
        revision_header,
        content_type,
    })
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct NoteMutationApiError {
    pub code: String,
    pub message: String,
    pub details: Value,
    pub retryable: bool,
    #[serde(skip)]
    pub status: Option<u16>,
}

impl NoteMutationApiError {
    fn transport() -> Self {
        Self {
            code: "transport_error".into(),
            message: "The note service could not be reached".into(),
            details: Value::Object(Default::default()),
            retryable: true,
            status: None,
        }
    }

    fn unexpected(status: u16) -> Self {
        Self {
            code: "unexpected_response".into(),
            message: "The note service returned an unexpected response".into(),
            details: Value::Object(Default::default()),
            retryable: status >= 500,
            status: Some(status),
        }
    }

    pub fn is_stale_revision(&self) -> bool {
        self.code == "stale_revision"
    }
}

impl fmt::Display for NoteMutationApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

fn decode_mutation_error(status: u16, body: &str) -> NoteMutationApiError {
    let mut error = serde_json::from_str::<NoteMutationApiError>(body)
        .unwrap_or_else(|_| NoteMutationApiError::unexpected(status));
    error.status = Some(status);
    error
}

async fn ok_or_mutation_error(resp: Response) -> Result<Response, NoteMutationApiError> {
    if resp.ok() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    Err(decode_mutation_error(status, &body))
}

// gloo-net (like the Fetch API) does NOT return Err on a 4xx/5xx status — .send() resolves fine and
// only the body read would fail. So without this check, a server error (e.g. "empty title") gets
// deserialized as the success DTO, failing with a confusing serde error instead of the real message.
// This reads the plain-text error body note-server returns and surfaces it. Errors are Strings so the
// server's actual message reaches the UI.
async fn ok_or_body_error(resp: Response) -> Result<Response, String> {
    if resp.ok() {
        Ok(resp)
    } else {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("server error {status}: {body}"))
    }
}

// ---- System ----

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncProfile {
    pub id: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncConnectionMode {
    Direct,
    Ssh,
    #[default]
    Mtls,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncSshSummary {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub has_identity_file: bool,
    pub has_known_hosts_file: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyncSshUpdate {
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub known_hosts_file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncConnectionSummary {
    #[serde(default)]
    pub mode: SyncConnectionMode,
    pub ssh: Option<SyncSshSummary>,
    pub id: String,
    pub url: String,
    pub max_blob_bytes: u64,
    pub has_client_cert: bool,
    pub has_client_key: bool,
    pub has_ca_cert: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SyncConnectionUpdate {
    pub mode: SyncConnectionMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SyncSshUpdate>,
    pub id: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,
    pub max_blob_bytes: u64,
}

pub async fn get_sync_connections() -> Result<Vec<SyncConnectionSummary>, String> {
    let response = Request::get("/api/system/sync/connections")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    ok_or_body_error(response)
        .await?
        .json()
        .await
        .map_err(|error| error.to_string())
}

pub async fn update_sync_connection(
    connection: &SyncConnectionUpdate,
) -> Result<SyncConnectionSummary, String> {
    let response = Request::put("/api/system/sync/connections")
        .json(connection)
        .map_err(|error| error.to_string())?
        .send()
        .await
        .map_err(|error| error.to_string())?;
    ok_or_body_error(response)
        .await?
        .json()
        .await
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncBlockedNote {
    pub note_id: String,
    pub event_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncDiagnostic {
    pub timestamp: i64,
    pub level: String,
    pub stage: String,
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncCurrentNote {
    pub id: String,
    pub title: Option<String>,
    pub phase: String,
    pub attachments_total: u64,
    pub attachments_completed: u64,
    pub attachment_bytes_total: u64,
    pub attachment_bytes_done: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncTaskProgress {
    pub id: String,
    pub operation: String,
    pub state: String,
    pub phase: String,
    pub updated_at: i64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncManagerProgress {
    pub mode: String,
    pub page_size: u64,
    pub pages_scanned: u64,
    pub pages_checked: u64,
    pub notes_scanned: u64,
    pub scan_complete: bool,
    pub source_cursor: Option<String>,
    pub last_progress_at: i64,
    pub state: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncDirectionProgress {
    pub run_id: String,
    pub phase: String,
    pub basis: String,
    pub notes_total: Option<u64>,
    pub notes_checked: u64,
    pub notes_equal: u64,
    pub notes_planned: u64,
    pub notes_completed: u64,
    pub notes_superseded: u64,
    pub notes_remaining: Option<u64>,
    pub blocked_notes: u64,
    pub current_note: Option<SyncCurrentNote>,
    #[serde(default)]
    pub active_task: Option<SyncTaskProgress>,
    #[serde(default)]
    pub manager: Option<SyncManagerProgress>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncProgress {
    pub updated_at: i64,
    pub tracked_notes: Option<u64>,
    pub upload: SyncDirectionProgress,
    pub download: SyncDirectionProgress,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct SyncStatus {
    pub profiles: Vec<SyncProfile>,
    pub state: String,
    pub last_error: Option<String>,
    pub last_success_at: Option<i64>,
    pub last_attempt_at: Option<i64>,
    pub next_retry_at: Option<i64>,
    #[serde(default)]
    pub diagnostics: Vec<SyncDiagnostic>,
    pub pending_notes: u64,
    pub initializing: bool,
    pub node_id: Option<String>,
    pub peer_node_id: Option<String>,
    #[serde(default)]
    pub blocked_notes: Vec<SyncBlockedNote>,
    #[serde(default)]
    pub blocked_notes_total: u64,
    #[serde(default)]
    pub progress: Option<SyncProgress>,
}

pub async fn get_sync_status() -> Result<SyncStatus, String> {
    let response = Request::get("/api/system/sync")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    ok_or_body_error(response)
        .await?
        .json()
        .await
        .map_err(|error| error.to_string())
}

pub async fn retry_sync() -> Result<(), String> {
    let response = Request::post("/api/system/sync/retry")
        .send()
        .await
        .map_err(|error| error.to_string())?;
    ok_or_body_error(response).await.map(|_| ())
}

pub async fn get_system_config() -> Result<SystemConfig, String> {
    let resp = Request::get("/api/system/config")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn update_system_config(config: &SystemConfig) -> Result<(), String> {
    let resp = Request::put("/api/system/config")
        .json(config)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp).await.map(|_| ())
}

pub async fn get_system_info() -> Result<SystemInfo, String> {
    let resp = Request::get("/api/system/info")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

// ---- Notes ----

pub fn attachment_url(base: &str, path: &str) -> String {
    let encoded_path = path
        .trim_start_matches("./")
        .trim_start_matches('/')
        .split('/')
        .map(urlencoding::encode)
        .collect::<Vec<_>>()
        .join("/");
    format!("{}/{encoded_path}", base.trim_end_matches('/'))
}

#[derive(Deserialize)]
struct SearchResultDto {
    id: String,
    title: String,
    revision: i64,
    score: f32,
    labels: Vec<(String, String)>,
    created_at: i64,
    updated_at: i64,
    #[serde(flatten)]
    location: NoteLocation,
}

impl From<SearchResultDto> for SearchResultSummary {
    fn from(dto: SearchResultDto) -> Self {
        Self {
            id: dto.id,
            title: dto.title,
            revision: dto.revision,
            location: dto.location,
            // Guard against a non-finite score from a malformed payload (breaks PartialEq/render).
            score: if dto.score.is_finite() {
                dto.score
            } else {
                0.0
            },
            labels: dto.labels,
            created_at: dto.created_at,
            updated_at: dto.updated_at,
        }
    }
}

pub fn label_filter_selector(filters: &[LabelFilter]) -> Option<String> {
    let terms = filters
        .iter()
        .filter_map(|filter| {
            if filter.operator == "==" {
                return (!filter.key.is_empty()).then(|| {
                    format!(
                        "~{}=={}",
                        urlencoding::encode(&filter.key),
                        urlencoding::encode(&filter.value)
                    )
                });
            }

            (!filter.key.trim().is_empty()).then(|| match filter.value.trim() {
                "" => filter.key.trim().to_string(),
                value => format!("{}{}{}", filter.key.trim(), filter.operator.trim(), value),
            })
        })
        .collect::<Vec<_>>();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join("&"))
    }
}

pub async fn search_filtered(
    query: &str,
    limit: usize,
    filters: &[LabelFilter],
    scope: &NoteScope,
) -> Result<Vec<SearchResultSummary>, String> {
    let mut body = serde_json::json!({ "query": query, "limit": limit });
    if let Some(selector) = label_filter_selector(filters) {
        body["label"] = serde_json::Value::String(selector);
    }
    scope.apply_to_body(&mut body);
    // POST, not GET: the browser Fetch API forbids a body on GET requests, and search params go in
    // the JSON body. note-server's /api/notes/search is registered as POST for this reason.
    let resp = Request::post("/api/notes/search")
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let dtos: Vec<SearchResultDto> = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(dtos.into_iter().map(SearchResultSummary::from).collect())
}

pub async fn save_note(
    title: &str,
    content: &str,
    attachments: &[NoteAttachment],
    labels: &[(String, String)],
    directory_id: Option<&str>,
) -> Result<String, String> {
    let attachments = attachments
        .iter()
        .map(NoteAttachmentRequestDto::from)
        .collect::<Vec<_>>();
    let mut body = serde_json::json!({
        "title": title,
        "content": content,
        "attachments": attachments,
        "labels": labels
    });
    if let Some(directory_id) = directory_id {
        body["directory_id"] = Value::from(directory_id);
    }
    #[derive(Deserialize)]
    struct SaveResp {
        id: String,
    }
    let resp = Request::post("/api/notes")
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let resp: SaveResp = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(resp.id)
}

#[derive(Serialize)]
struct NoteAttachmentRequestDto<'a> {
    id: &'a str,
    path: &'a str,
    mime: &'a str,
    description: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_base64: Option<&'a str>,
}

impl<'a> From<&'a NoteAttachment> for NoteAttachmentRequestDto<'a> {
    fn from(attachment: &'a NoteAttachment) -> Self {
        let (content, content_base64) = match &attachment.content {
            AttachmentContent::Text(content) => (Some(content.as_str()), None),
            AttachmentContent::Base64(content) => (None, Some(content.as_str())),
        };
        Self {
            id: &attachment.id,
            path: &attachment.path,
            mime: &attachment.mime,
            description: &attachment.description,
            content,
            content_base64,
        }
    }
}

#[derive(Deserialize)]
struct NoteAttachmentMetadataDto {
    id: String,
    path: String,
    mime: String,
    #[serde(default)]
    description: String,
}

fn attachment_content_from_bytes(bytes: Vec<u8>) -> AttachmentContent {
    match String::from_utf8(bytes) {
        Ok(content) => AttachmentContent::Text(content),
        Err(error) => AttachmentContent::Base64(STANDARD.encode(error.into_bytes())),
    }
}

async fn fetch_note_attachment(
    note_id: &str,
    metadata: NoteAttachmentMetadataDto,
) -> Result<NoteAttachment, String> {
    let base = format!("/api/notes/{note_id}/attachments");
    let url = attachment_url(&base, &metadata.path);
    let resp = Request::get(&url).send().await.map_err(|e| e.to_string())?;
    let bytes = ok_or_body_error(resp)
        .await?
        .binary()
        .await
        .map_err(|e| e.to_string())?;
    Ok(NoteAttachment {
        id: metadata.id,
        path: metadata.path,
        mime: metadata.mime,
        description: metadata.description,
        content: attachment_content_from_bytes(bytes),
    })
}

#[derive(Deserialize)]
struct NoteDto {
    id: String,
    title: String,
    content: String,
    #[serde(default)]
    attachments: Vec<NoteAttachmentMetadataDto>,
    labels: Vec<(String, String)>,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
    revision: i64,
    #[serde(flatten)]
    location: NoteLocation,
    #[serde(default)]
    breadcrumbs: Vec<DirectoryCrumb>,
}

#[derive(Deserialize)]
struct NoteListDto {
    id: String,
    title: String,
    labels: Vec<(String, String)>,
    #[serde(default)]
    created_at: i64,
    #[serde(default)]
    updated_at: i64,
    revision: i64,
    #[serde(flatten)]
    location: NoteLocation,
}

impl From<NoteListDto> for NoteSummary {
    fn from(note: NoteListDto) -> Self {
        Self {
            id: note.id,
            title: note.title,
            content: String::new(),
            attachments: Vec::new(),
            labels: note.labels,
            created_at: note.created_at,
            updated_at: note.updated_at,
            revision: note.revision,
            location: note.location,
            breadcrumbs: Vec::new(),
        }
    }
}

pub struct NotesPage {
    pub notes: Vec<NoteSummary>,
    pub total: usize,
}

#[derive(Deserialize)]
struct CountNotesDto {
    total: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardLabel {
    pub key: String,
    pub description: String,
    pub value_type: String,
    pub count: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardCategoryValue {
    pub value: String,
    pub count: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardCategory {
    pub key: String,
    pub description: String,
    pub values: Vec<DashboardCategoryValue>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardNote {
    pub id: String,
    pub title: String,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardEmbeddingNote {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct DashboardSummary {
    pub note_count: usize,
    pub embedded_note_count: usize,
    pub embedding_note: Option<DashboardEmbeddingNote>,
    pub label_count: usize,
    pub last_updated_at: Option<i64>,
    pub labels: Vec<DashboardLabel>,
    pub categories: Vec<DashboardCategory>,
    pub recent_updates: Vec<DashboardNote>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DashboardFetch {
    Modified {
        summary: DashboardSummary,
        etag: Option<String>,
    },
    NotModified,
}

fn notes_list_url(
    filters: &[LabelFilter],
    limit: Option<usize>,
    offset: Option<usize>,
    scope: &NoteScope,
) -> String {
    let mut params = Vec::new();
    if let Some(selector) = label_filter_selector(filters) {
        params.push(format!("label={}", urlencoding::encode(&selector)));
    }
    if let Some(limit) = limit {
        params.push(format!("limit={limit}"));
    }
    if let Some(offset) = offset {
        params.push(format!("offset={offset}"));
    }
    scope.apply_to_query(&mut params);
    if params.is_empty() {
        "/api/notes".to_string()
    } else {
        format!("/api/notes?{}", params.join("&"))
    }
}

fn notes_count_url(filters: &[LabelFilter], scope: &NoteScope) -> String {
    let mut params = Vec::new();
    if let Some(selector) = label_filter_selector(filters) {
        params.push(format!("label={}", urlencoding::encode(&selector)));
    }
    scope.apply_to_query(&mut params);
    if params.is_empty() {
        "/api/notes/count".to_string()
    } else {
        format!("/api/notes/count?{}", params.join("&"))
    }
}

async fn fetch_note_summaries(
    filters: &[LabelFilter],
    limit: usize,
    offset: usize,
    scope: &NoteScope,
) -> Result<Vec<NoteSummary>, String> {
    let url = notes_list_url(filters, Some(limit), Some(offset), scope);
    let resp = Request::get(&url).send().await.map_err(|e| e.to_string())?;
    let dtos: Vec<NoteListDto> = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(dtos.into_iter().map(NoteSummary::from).collect())
}

pub async fn count_notes_filtered(
    filters: &[LabelFilter],
    scope: &NoteScope,
) -> Result<usize, String> {
    let resp = Request::get(&notes_count_url(filters, scope))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let count: CountNotesDto = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(count.total)
}

pub async fn dashboard(etag: Option<&str>) -> Result<DashboardFetch, String> {
    let mut request = Request::get("/api/dashboard");
    if let Some(etag) = etag {
        request = request.header("If-None-Match", etag);
    }
    let resp = request.send().await.map_err(|e| e.to_string())?;
    if resp.status() == 304 {
        return Ok(DashboardFetch::NotModified);
    }
    let etag = resp.headers().get("ETag");
    let summary = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(DashboardFetch::Modified { summary, etag })
}

pub async fn list_notes_page(
    filters: &[LabelFilter],
    limit: usize,
    offset: usize,
    scope: &NoteScope,
) -> Result<NotesPage, String> {
    let notes = fetch_note_summaries(filters, limit, offset, scope).await?;
    let total = count_notes_filtered(filters, scope).await?;

    Ok(NotesPage { notes, total })
}

pub async fn get_note(id: &str) -> Result<NoteSummary, String> {
    let resp = Request::get(&format!("/api/notes/{id}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let d: NoteDto = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let mut attachments = Vec::with_capacity(d.attachments.len());
    for attachment in d.attachments {
        attachments.push(fetch_note_attachment(&d.id, attachment).await?);
    }
    Ok(NoteSummary {
        id: d.id,
        title: d.title,
        content: d.content,
        attachments,
        labels: d.labels,
        created_at: d.created_at,
        updated_at: d.updated_at,
        revision: d.revision,
        location: d.location,
        breadcrumbs: d.breadcrumbs,
    })
}

fn update_note_body(
    title: &str,
    content: &str,
    attachments: &[NoteAttachment],
    labels: &[(String, String)],
    expected_revision: i64,
) -> Value {
    let attachments = attachments
        .iter()
        .map(NoteAttachmentRequestDto::from)
        .collect::<Vec<_>>();
    serde_json::json!({
        "expected_revision": expected_revision,
        "title": title,
        "content": content,
        "attachments": attachments,
        "labels": labels
    })
}

fn mutation_url(base: &str, expected_revision: i64) -> String {
    format!("{base}?expected_revision={expected_revision}")
}

pub async fn update_note(
    id: &str,
    title: &str,
    content: &str,
    attachments: &[NoteAttachment],
    labels: &[(String, String)],
    expected_revision: i64,
) -> Result<i64, NoteMutationApiError> {
    let body = update_note_body(title, content, attachments, labels, expected_revision);
    let resp = Request::put(&format!("/api/notes/{id}"))
        .json(&body)
        .map_err(|_| NoteMutationApiError::transport())?
        .send()
        .await
        .map_err(|_| NoteMutationApiError::transport())?;
    let note: NoteDto = ok_or_mutation_error(resp)
        .await?
        .json()
        .await
        .map_err(|_| NoteMutationApiError::unexpected(200))?;
    Ok(note.revision)
}

pub async fn delete_note(id: &str, expected_revision: i64) -> Result<(), NoteMutationApiError> {
    let resp = Request::delete(&mutation_url(
        &format!("/api/notes/{id}"),
        expected_revision,
    ))
    .send()
    .await
    .map_err(|_| NoteMutationApiError::transport())?;
    ok_or_mutation_error(resp).await.map(|_| ())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BatchNoteTarget {
    id: String,
    expected_revision: i64,
}

impl BatchNoteTarget {
    pub fn new(id: impl Into<String>, expected_revision: i64) -> Self {
        Self {
            id: id.into(),
            expected_revision,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BatchLabelAction {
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

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct BatchLabelResult {
    pub requested: usize,
    pub updated: usize,
    pub unchanged: usize,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct BatchDeleteResult {
    pub requested: usize,
    pub deleted: usize,
}

#[derive(Serialize)]
struct BatchLabelRequest<'a> {
    notes: &'a [BatchNoteTarget],
    action: &'a BatchLabelAction,
}

#[derive(Serialize)]
struct BatchDeleteRequest<'a> {
    notes: &'a [BatchNoteTarget],
}

fn batch_label_body(targets: &[BatchNoteTarget], action: &BatchLabelAction) -> Value {
    serde_json::to_value(BatchLabelRequest {
        notes: targets,
        action,
    })
    .expect("serialize selected-note request")
}

fn batch_delete_body(targets: &[BatchNoteTarget]) -> Value {
    serde_json::to_value(BatchDeleteRequest { notes: targets })
        .expect("serialize selected-note request")
}

pub async fn batch_update_note_labels(
    targets: &[BatchNoteTarget],
    action: &BatchLabelAction,
) -> Result<BatchLabelResult, NoteMutationApiError> {
    let resp = Request::post("/api/notes/batch-labels")
        .json(&batch_label_body(targets, action))
        .map_err(|_| NoteMutationApiError::transport())?
        .send()
        .await
        .map_err(|_| NoteMutationApiError::transport())?;
    ok_or_mutation_error(resp)
        .await?
        .json()
        .await
        .map_err(|_| NoteMutationApiError::unexpected(200))
}

pub async fn batch_delete_notes(
    targets: &[BatchNoteTarget],
) -> Result<BatchDeleteResult, NoteMutationApiError> {
    let resp = Request::post("/api/notes/batch-delete")
        .json(&batch_delete_body(targets))
        .map_err(|_| NoteMutationApiError::transport())?
        .send()
        .await
        .map_err(|_| NoteMutationApiError::transport())?;
    ok_or_mutation_error(resp)
        .await?
        .json()
        .await
        .map_err(|_| NoteMutationApiError::unexpected(200))
}

#[derive(Deserialize)]
struct TrashNoteDto {
    id: String,
    title: String,
    labels: Vec<(String, String)>,
    created_at: i64,
    updated_at: i64,
    deleted_at: i64,
    revision: i64,
    #[serde(flatten)]
    location: NoteLocation,
}

pub async fn list_deleted_notes(scope: &NoteScope) -> Result<Vec<DeletedNoteSummary>, String> {
    let mut params = Vec::new();
    scope.apply_to_query(&mut params);
    let url = if params.is_empty() {
        "/api/trash".to_owned()
    } else {
        format!("/api/trash?{}", params.join("&"))
    };
    let resp = Request::get(&url).send().await.map_err(|e| e.to_string())?;
    let notes: Vec<TrashNoteDto> = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(notes
        .into_iter()
        .map(|note| DeletedNoteSummary {
            id: note.id,
            title: note.title,
            labels: note.labels,
            created_at: note.created_at,
            updated_at: note.updated_at,
            deleted_at: note.deleted_at,
            revision: note.revision,
            location: note.location,
        })
        .collect())
}

pub async fn permanently_delete_note(
    id: &str,
    expected_revision: i64,
) -> Result<(), NoteMutationApiError> {
    let resp = Request::delete(&mutation_url(
        &format!("/api/trash/{id}"),
        expected_revision,
    ))
    .send()
    .await
    .map_err(|_| NoteMutationApiError::transport())?;
    ok_or_mutation_error(resp).await.map(|_| ())
}

fn restore_notes_body(notes: &[DeletedNoteSummary]) -> Value {
    let notes = notes
        .iter()
        .map(|note| {
            serde_json::json!({
                "id": note.id,
                "expected_revision": note.revision,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({ "notes": notes })
}

pub async fn restore_deleted_notes(
    notes: &[DeletedNoteSummary],
) -> Result<(), NoteMutationApiError> {
    let resp = Request::post("/api/trash/restore")
        .json(&restore_notes_body(notes))
        .map_err(|_| NoteMutationApiError::transport())?
        .send()
        .await
        .map_err(|_| NoteMutationApiError::transport())?;
    ok_or_mutation_error(resp).await.map(|_| ())
}

// ---- Labels ----

#[derive(Deserialize)]
pub struct LabelUsage {
    pub key: String,
    pub description: String,
    pub value_type: String,
    pub note_count: Option<usize>,
}

pub async fn list_label_usage() -> Result<Vec<LabelUsage>, String> {
    get_label_catalog("/api/labels?include_usage=true").await
}

async fn get_label_catalog(url: &str) -> Result<Vec<LabelUsage>, String> {
    let resp = Request::get(url).send().await.map_err(|e| e.to_string())?;
    ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn list_labels() -> Result<Vec<LabelKey>, String> {
    Ok(get_label_catalog("/api/labels")
        .await?
        .into_iter()
        .map(|label| LabelKey {
            key: label.key,
            description: label.description,
            value_type: label.value_type,
        })
        .collect())
}

pub async fn clear_unused_labels() -> Result<u64, String> {
    #[derive(Deserialize)]
    struct ClearUnusedLabelsResponse {
        deleted_count: u64,
    }

    let resp = Request::post("/api/labels/actions/clear-unused")
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let result: ClearUnusedLabelsResponse = ok_or_body_error(resp)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    Ok(result.deleted_count)
}

pub async fn create_label(key: &str, description: &str, value_type: &str) -> Result<(), String> {
    let body = serde_json::json!({
        "key": key,
        "description": description,
        "value_type": value_type
    });
    let resp = Request::post("/api/labels")
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp).await.map(|_| ())
}

pub async fn update_label(key: &str, description: &str, value_type: &str) -> Result<(), String> {
    let body = serde_json::json!({ "description": description, "value_type": value_type });
    let resp = Request::put(&format!("/api/labels/{key}"))
        .json(&body)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp).await.map(|_| ())
}

pub async fn delete_label(key: &str) -> Result<(), String> {
    let resp = Request::delete(&format!("/api/labels/{key}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    ok_or_body_error(resp).await.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_progress_preserves_independent_rounds_and_unknown_totals() {
        let direction = serde_json::json!({
            "run_id": "upload-1", "phase": "transferring", "basis": "remote_verified",
            "notes_total": 4, "notes_checked": 4, "notes_equal": 2,
            "notes_planned": 2, "notes_completed": 1, "notes_superseded": 0,
            "notes_remaining": 1, "blocked_notes": 0,
            "current_note": {"id": "note-1", "title": "<script>Title</script>",
                "phase": "awaiting_commit", "attachments_total": 1,
                "attachments_completed": 1, "attachment_bytes_total": 100,
                "attachment_bytes_done": 100}
        });
        let mut download = direction.clone();
        download["run_id"] = serde_json::json!("download-1");
        download["notes_total"] = serde_json::Value::Null;
        download["notes_remaining"] = serde_json::Value::Null;
        download["current_note"] = serde_json::Value::Null;
        download["manager"] = serde_json::json!({
            "mode": "initial_scan", "page_size": 32, "pages_scanned": 2,
            "pages_checked": 1, "notes_scanned": 64, "scan_complete": false,
            "source_cursor": "aaaaaaaa-aaaa-4aaa-aaaa-aaaaaaaaaaaa",
            "last_progress_at": 1_699_999_000_000_i64
        });
        let progress: SyncProgress = serde_json::from_value(serde_json::json!({
            "updated_at": 1_700_000_000_000_i64, "tracked_notes": 1761,
            "upload": direction, "download": download
        }))
        .unwrap();
        assert_eq!(progress.upload.notes_completed, 1);
        assert_eq!(progress.tracked_notes, Some(1761));
        assert_eq!(
            progress.upload.current_note.unwrap().phase,
            "awaiting_commit"
        );
        assert_eq!(progress.download.notes_total, None);
        assert_eq!(progress.download.notes_remaining, None);
        assert_eq!(progress.download.run_id, "download-1");
        assert!(progress.upload.manager.is_none());
        let manager = progress.download.manager.unwrap();
        assert_eq!(manager.pages_scanned, 2);
        assert_eq!(manager.pages_checked, 1);
        assert!(!manager.scan_complete);
        assert!(manager.last_progress_at < progress.updated_at);
    }

    #[test]
    fn sync_status_rejects_malformed_progress_instead_of_silently_discarding_it() {
        let response = serde_json::json!({
            "profiles": [], "state": "connected", "last_error": null,
            "last_success_at": null, "pending_notes": 0, "initializing": false,
            "node_id": null, "peer_node_id": null,
            "progress": { "updated_at": "invalid", "upload": {}, "download": {} }
        });
        assert!(serde_json::from_value::<SyncStatus>(response).is_err());
    }

    #[test]
    fn sync_status_rejects_malformed_connection_diagnostics() {
        let response = serde_json::json!({
            "profiles": [],
            "state": "disconnected",
            "last_error": null,
            "last_success_at": null,
            "pending_notes": 1,
            "initializing": false,
            "node_id": null,
            "peer_node_id": null,
            "diagnostics": [{ "timestamp": "invalid" }]
        });
        assert!(serde_json::from_value::<SyncStatus>(response).is_err());
    }

    #[test]
    fn sync_status_reads_diagnostics_and_accepts_legacy_responses() {
        let mut response = serde_json::json!({
            "profiles": [],
            "state": "error",
            "last_error": "WebSocket upgrade rejected with HTTP 403.",
            "last_success_at": null,
            "pending_notes": 1,
            "initializing": false,
            "node_id": null,
            "peer_node_id": null
        });
        let legacy: SyncStatus = serde_json::from_value(response.clone()).unwrap();
        assert!(legacy.diagnostics.is_empty());
        assert!(legacy.progress.is_none());
        assert_eq!(legacy.blocked_notes_total, 0);
        assert_eq!(legacy.last_attempt_at, None);
        assert_eq!(legacy.next_retry_at, None);

        response["last_attempt_at"] = serde_json::json!(1_700_000_000_000_i64);
        response["next_retry_at"] = serde_json::json!(1_700_000_005_000_i64);
        response["blocked_notes_total"] = serde_json::json!(65);
        response["diagnostics"] = serde_json::json!([{
            "timestamp": 1_700_000_000_100_i64,
            "level": "error",
            "stage": "websocket",
            "code": "websocket_upgrade_rejected",
            "message": "WebSocket upgrade rejected with HTTP 403."
        }]);
        let current: SyncStatus = serde_json::from_value(response).unwrap();
        assert_eq!(current.last_attempt_at, Some(1_700_000_000_000));
        assert_eq!(current.next_retry_at, Some(1_700_000_005_000));
        assert_eq!(current.blocked_notes_total, 65);
        assert_eq!(
            current.diagnostics,
            vec![SyncDiagnostic {
                timestamp: 1_700_000_000_100,
                level: "error".into(),
                stage: "websocket".into(),
                code: "websocket_upgrade_rejected".into(),
                message: "WebSocket upgrade rejected with HTTP 403.".into(),
            }]
        );
    }

    fn attachment(content: AttachmentContent) -> NoteAttachment {
        NoteAttachment {
            id: "file-1".to_string(),
            path: "./file.dat".to_string(),
            mime: "application/octet-stream".to_string(),
            description: String::new(),
            content,
        }
    }

    #[test]
    fn attachment_requests_send_exactly_one_content_representation() {
        let text = attachment(AttachmentContent::Text("hello".to_string()));
        let text = serde_json::to_value(NoteAttachmentRequestDto::from(&text)).unwrap();
        assert_eq!(text["content"], "hello");
        assert!(text.get("content_base64").is_none());

        let binary = attachment(AttachmentContent::Base64("/wA=".to_string()));
        let binary = serde_json::to_value(NoteAttachmentRequestDto::from(&binary)).unwrap();
        assert_eq!(binary["content_base64"], "/wA=");
        assert!(binary.get("content").is_none());
    }

    #[test]
    fn attachment_metadata_responses_do_not_require_inline_content() {
        let metadata: NoteAttachmentMetadataDto = serde_json::from_value(serde_json::json!({
            "id": "file-1",
            "path": "./report.txt",
            "mime": "text/plain",
            "description": "Quarterly report",
        }))
        .unwrap();

        assert_eq!(metadata.id, "file-1");
        assert_eq!(metadata.path, "./report.txt");
        assert_eq!(metadata.mime, "text/plain");
        assert_eq!(metadata.description, "Quarterly report");
    }

    #[test]
    fn attachment_content_from_utf8_bytes_is_text() {
        let content = attachment_content_from_bytes(b"hello".to_vec());

        assert_eq!(content, AttachmentContent::Text("hello".to_string()));
    }

    #[test]
    fn attachment_content_from_invalid_utf8_bytes_is_base64() {
        let content = attachment_content_from_bytes(vec![0xff, 0x00]);

        assert_eq!(content, AttachmentContent::Base64("/wA=".to_string()));
    }

    #[test]
    fn attachment_urls_encode_each_path_segment() {
        assert_eq!(
            attachment_url(
                "/api/notes/note-1/attachments/",
                "./images/report #1?progress=50%.png"
            ),
            "/api/notes/note-1/attachments/images/report%20%231%3Fprogress%3D50%25.png"
        );
    }

    #[test]
    fn ordinary_note_mutations_include_the_loaded_revision() {
        let update = update_note_body("Title", "Body", &[], &[], 7);
        assert_eq!(update["expected_revision"], 7);
        assert_eq!(
            mutation_url("/api/notes/note-1", 7),
            "/api/notes/note-1?expected_revision=7"
        );

        let notes = vec![DeletedNoteSummary {
            id: "note-1".into(),
            title: "Title".into(),
            labels: vec![],
            created_at: 0,
            updated_at: 0,
            deleted_at: 0,
            revision: 8,
            location: NoteLocation::default(),
        }];
        assert_eq!(
            restore_notes_body(&notes),
            serde_json::json!({"notes": [{"id": "note-1", "expected_revision": 8}]})
        );
    }

    #[test]
    fn structured_stale_revision_errors_are_decoded_without_losing_details() {
        let error = decode_mutation_error(
            409,
            r#"{"code":"stale_revision","message":"the note changed after it was read","details":{"note_id":"note-1","expected_revision":5,"current_revision":6},"retryable":false}"#,
        );

        assert!(error.is_stale_revision());
        assert_eq!(error.details["expected_revision"], 5);
        assert_eq!(error.details["current_revision"], 6);
        assert_eq!(error.status, Some(409));
        assert!(!error.retryable);
    }

    #[test]
    fn batch_label_body_preserves_visible_target_order_and_revisions() {
        let targets = vec![
            BatchNoteTarget::new("visible-second", 12),
            BatchNoteTarget::new("visible-first", 4),
        ];

        assert_eq!(
            batch_label_body(
                &targets,
                &BatchLabelAction::Add {
                    key: "project".into(),
                    value: "agent-note".into(),
                },
            ),
            serde_json::json!({
                "notes": [
                    {"id": "visible-second", "expected_revision": 12},
                    {"id": "visible-first", "expected_revision": 4}
                ],
                "action": {"type": "add", "key": "project", "value": "agent-note"}
            })
        );
    }

    #[test]
    fn batch_label_update_body_uses_the_exact_tagged_shape() {
        assert_eq!(
            batch_label_body(
                &[BatchNoteTarget::new("note-1", 7)],
                &BatchLabelAction::Update {
                    from_key: "project".into(),
                    key: "team".into(),
                    value: "platform".into(),
                },
            ),
            serde_json::json!({
                "notes": [{"id": "note-1", "expected_revision": 7}],
                "action": {
                    "type": "update",
                    "from_key": "project",
                    "key": "team",
                    "value": "platform"
                }
            })
        );
    }

    #[test]
    fn batch_label_remove_body_uses_the_exact_tagged_shape() {
        assert_eq!(
            batch_label_body(
                &[BatchNoteTarget::new("note-1", 7)],
                &BatchLabelAction::Remove {
                    key: "obsolete".into(),
                },
            ),
            serde_json::json!({
                "notes": [{"id": "note-1", "expected_revision": 7}],
                "action": {"type": "remove", "key": "obsolete"}
            })
        );
    }

    #[test]
    fn batch_delete_body_preserves_visible_target_order_and_revisions() {
        let targets = vec![
            BatchNoteTarget::new("visible-second", 12),
            BatchNoteTarget::new("visible-first", 4),
        ];

        assert_eq!(
            batch_delete_body(&targets),
            serde_json::json!({
                "notes": [
                    {"id": "visible-second", "expected_revision": 12},
                    {"id": "visible-first", "expected_revision": 4}
                ]
            })
        );
    }

    #[test]
    fn batch_label_result_deserializes_the_exact_response_body() {
        let result = serde_json::from_value::<BatchLabelResult>(serde_json::json!({
            "requested": 3,
            "updated": 2,
            "unchanged": 1
        }))
        .unwrap();

        assert_eq!(
            result,
            BatchLabelResult {
                requested: 3,
                updated: 2,
                unchanged: 1,
            }
        );
    }

    #[test]
    fn batch_delete_result_deserializes_the_exact_response_body() {
        let result = serde_json::from_value::<BatchDeleteResult>(serde_json::json!({
            "requested": 3,
            "deleted": 3
        }))
        .unwrap();

        assert_eq!(
            result,
            BatchDeleteResult {
                requested: 3,
                deleted: 3,
            }
        );
    }

    #[test]
    fn search_results_require_the_revision_needed_for_follow_up_mutations() {
        let result: SearchResultDto = serde_json::from_value(serde_json::json!({
            "id": "note-1",
            "title": "Match",
            "revision": 4,
            "score": 0.25,
            "labels": [["project", "agent-note"]],
            "created_at": 1_700_000_000,
            "updated_at": 1_700_000_060
        }))
        .unwrap();
        let summary: SearchResultSummary = result.into();
        assert_eq!(summary.revision, 4);
        assert_eq!(
            summary.labels,
            vec![("project".into(), "agent-note".into())]
        );
        assert_eq!(summary.created_at, 1_700_000_000);
        assert_eq!(summary.updated_at, 1_700_000_060);
        assert!(
            serde_json::from_value::<SearchResultDto>(serde_json::json!({
                "id": "note-1",
                "title": "Match",
                "score": 0.25,
                "labels": [["project", "agent-note"]],
                "created_at": 1_700_000_000,
                "updated_at": 1_700_000_060
            }))
            .is_err()
        );
    }

    #[test]
    fn search_result_mapping_sanitizes_non_finite_scores_without_losing_metadata() {
        let result = SearchResultDto {
            id: "note-1".into(),
            title: "Match".into(),
            revision: 4,
            score: f32::NAN,
            labels: vec![("project".into(), "agent-note".into())],
            created_at: 1_700_000_000,
            updated_at: 1_700_000_060,
            location: NoteLocation::default(),
        };

        let summary: SearchResultSummary = result.into();
        assert_eq!(summary.score, 0.0);
        assert_eq!(
            summary.labels,
            vec![("project".into(), "agent-note".into())]
        );
        assert_eq!(summary.created_at, 1_700_000_000);
        assert_eq!(summary.updated_at, 1_700_000_060);
    }

    #[test]
    fn ordinary_note_reads_require_the_authoritative_revision() {
        let note = serde_json::from_value::<NoteDto>(serde_json::json!({
            "id": "note-1",
            "title": "Title",
            "content": "Body",
            "attachments": [],
            "labels": [],
            "created_at": 1,
            "updated_at": 1
        }));

        assert!(note.is_err());
    }

    #[test]
    fn malformed_error_responses_use_safe_fallback_copy() {
        let error = decode_mutation_error(502, "proxy secret must not reach the UI");

        assert_eq!(error.code, "unexpected_response");
        assert!(error.retryable);
        assert!(!error.to_string().contains("proxy secret"));
    }

    #[test]
    fn dashboard_summary_deserializes_category_values() {
        let summary: DashboardSummary = serde_json::from_value(serde_json::json!({
            "note_count": 7,
            "embedded_note_count": 5,
            "embedding_note": { "id": "note-5", "title": "Embedded note" },
            "label_count": 3,
            "last_updated_at": 1_723_456_789,
            "labels": [{
                "key": "project",
                "description": "Project",
                "value_type": "text",
                "count": 2
            }],
            "categories": [{
                "key": "project",
                "description": "Project",
                "values": [{ "value": "yellow-dog", "count": 2 }]
            }],
            "recent_updates": [{
                "id": "note-7",
                "title": "Latest note",
                "updated_at": 1_723_456_789
            }]
        }))
        .unwrap();

        assert_eq!(summary.categories.len(), 1);
        assert_eq!(summary.categories[0].key, "project");
        assert_eq!(summary.categories[0].description, "Project");
        assert_eq!(summary.categories[0].values[0].value, "yellow-dog");
        assert_eq!(summary.categories[0].values[0].count, 2);
    }

    #[test]
    fn pdf_export_url_captures_exact_note_and_positive_revision() {
        assert_eq!(
            pdf_export_url("note/a ?", 7),
            "/api/notes/note%2Fa%20%3F/export/pdf?expected_revision=7"
        );
    }

    #[test]
    fn export_capabilities_decode_configuration_without_health_claims() {
        assert_eq!(
            decode_export_capabilities(r#"{"markdown":true,"pdf":false}"#).unwrap(),
            ExportCapabilities {
                markdown: true,
                pdf: false,
            }
        );
        assert!(decode_export_capabilities("not-json").is_err());
    }
}
