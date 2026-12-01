use note_attachments::{
    AttachmentStore, AttachmentStoreInfo, DeleteObjectOutcome, PutObjectRequest, StoredObject,
};
use note_core::LabelSelector;
use note_pipelines::EmbeddingJobNotifier;
use note_storage::{
    ActiveNoteSource, AttachmentMetadataUpdate, AttachmentOperation, AttachmentOperationRepository,
    AttachmentOperationStatus, BackendInfo, CompareAndSwap, ConditionalUpdate, DeletedNoteSnapshot,
    EmbeddingDashboardStatus, EmbeddingJob, EmbeddingRepository, LabelRepository,
    NewAttachmentOperation, NewNote, NewOrgAttempt, NewOrgDocument, NewOrgEvent, NewOrgWorkspace,
    NoteChunk, NoteFieldsUpdate, NoteMutationResult, NoteUpdate, NotesRepository, OrgAttempt,
    OrgAttemptUpdate, OrgDocument, OrgDocumentOwnershipMove, OrgDocumentOwnershipMoveResult,
    OrgDocumentUpdate, OrgEvent, OrgLease, OrgOperationalQuery, OrgOperationalRow,
    OrgProjectedWorkItem, OrgRepository, OrgWorkspace, OrgWorkspaceOperationalSummary,
    OrgWorkspaceUpdate, RetrievalRepository, SettingsRepository, StorageBackend, StorageError,
    StorageErrorKind, StorageResult, StorageSession, StorageTransaction, StoredOrgOperation,
    TransactionMode, UpsertNoteChunk,
};
use std::{
    any::Any,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub type EventLog = Arc<Mutex<Vec<String>>>;

pub fn event_log() -> EventLog {
    Arc::new(Mutex::new(Vec::new()))
}

pub struct EventStorageBackend {
    inner: Arc<dyn StorageBackend>,
    events: EventLog,
    fail_begin: Arc<AtomicBool>,
    fail_commit: Arc<AtomicBool>,
    fail_commit_ack: Arc<AtomicBool>,
    fail_rollback: Arc<AtomicBool>,
    fail_repository_calls: Arc<Mutex<VecDeque<String>>>,
    repository_call_counts: Arc<Mutex<HashMap<String, usize>>>,
    matching_note_ids_for_update_override: Arc<Mutex<Option<Vec<String>>>>,
    noop_set_note_label_ids: Arc<Mutex<HashSet<String>>>,
    set_note_label_note_ids: Arc<Mutex<Vec<String>>>,
}

impl EventStorageBackend {
    pub fn new(inner: Arc<dyn StorageBackend>, events: EventLog) -> Self {
        Self {
            inner,
            events,
            fail_begin: Arc::new(AtomicBool::new(false)),
            fail_commit: Arc::new(AtomicBool::new(false)),
            fail_commit_ack: Arc::new(AtomicBool::new(false)),
            fail_rollback: Arc::new(AtomicBool::new(false)),
            fail_repository_calls: Arc::new(Mutex::new(VecDeque::new())),
            repository_call_counts: Arc::new(Mutex::new(HashMap::new())),
            matching_note_ids_for_update_override: Arc::new(Mutex::new(None)),
            noop_set_note_label_ids: Arc::new(Mutex::new(HashSet::new())),
            set_note_label_note_ids: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn fail_next_commit(&self) {
        self.fail_commit.store(true, Ordering::SeqCst);
    }

    pub fn fail_next_commit_acknowledgement(&self) {
        self.fail_commit_ack.store(true, Ordering::SeqCst);
    }

    pub fn fail_next_rollback(&self) {
        self.fail_rollback.store(true, Ordering::SeqCst);
    }

    pub fn fail_next_begin(&self) {
        self.fail_begin.store(true, Ordering::SeqCst);
    }

    pub fn fail_next_repository_call(&self, name: &str) {
        self.fail_repository_calls
            .lock()
            .unwrap()
            .push_back(name.to_string());
    }

    pub fn repository_call_count(&self, name: &str) -> usize {
        self.repository_call_counts
            .lock()
            .unwrap()
            .get(name)
            .copied()
            .unwrap_or_default()
    }

    pub fn override_bulk_label_noops(&self, note_ids: Vec<String>) {
        *self.noop_set_note_label_ids.lock().unwrap() = note_ids.iter().cloned().collect();
        *self.matching_note_ids_for_update_override.lock().unwrap() = Some(note_ids);
        self.set_note_label_note_ids.lock().unwrap().clear();
    }

    pub fn set_note_label_note_ids(&self) -> Vec<String> {
        self.set_note_label_note_ids.lock().unwrap().clone()
    }
}

struct EventTransaction {
    inner: Box<dyn StorageTransaction>,
    events: EventLog,
    fail_commit: Arc<AtomicBool>,
    fail_commit_ack: Arc<AtomicBool>,
    fail_rollback: Arc<AtomicBool>,
    fail_repository_calls: Arc<Mutex<VecDeque<String>>>,
    repository_call_counts: Arc<Mutex<HashMap<String, usize>>>,
    matching_note_ids_for_update_override: Arc<Mutex<Option<Vec<String>>>>,
    noop_set_note_label_ids: Arc<Mutex<HashSet<String>>>,
    set_note_label_note_ids: Arc<Mutex<Vec<String>>>,
}

struct EventSession {
    inner: Box<dyn StorageSession>,
    fail_repository_calls: Arc<Mutex<VecDeque<String>>>,
    repository_call_counts: Arc<Mutex<HashMap<String, usize>>>,
    matching_note_ids_for_update_override: Arc<Mutex<Option<Vec<String>>>>,
    noop_set_note_label_ids: Arc<Mutex<HashSet<String>>>,
    set_note_label_note_ids: Arc<Mutex<Vec<String>>>,
}

impl EventTransaction {
    fn fail_if_requested(&self, name: &str) -> StorageResult<()> {
        *self
            .repository_call_counts
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default() += 1;
        let mut failures = self.fail_repository_calls.lock().unwrap();
        if failures.front().is_some_and(|failure| failure == name) {
            failures.pop_front();
            return Err(StorageError::new(
                StorageErrorKind::Operation,
                format!("controlled repository failure at {name}"),
            ));
        }
        Ok(())
    }

    fn repository_override<T: 'static>(&self, name: &str) -> Option<T> {
        if name != "matching_note_ids_for_update" {
            return None;
        }
        let note_ids = self
            .matching_note_ids_for_update_override
            .lock()
            .unwrap()
            .clone()?;
        let value: Box<dyn Any> = Box::new(note_ids);
        value.downcast::<T>().ok().map(|value| *value)
    }
}

impl EventSession {
    fn fail_if_requested(&self, name: &str) -> StorageResult<()> {
        *self
            .repository_call_counts
            .lock()
            .unwrap()
            .entry(name.to_string())
            .or_default() += 1;
        let mut failures = self.fail_repository_calls.lock().unwrap();
        if failures.front().is_some_and(|failure| failure == name) {
            failures.pop_front();
            return Err(StorageError::new(
                StorageErrorKind::Operation,
                format!("controlled repository failure at {name}"),
            ));
        }
        Ok(())
    }

    fn repository_override<T: 'static>(&self, name: &str) -> Option<T> {
        if name != "matching_note_ids_for_update" {
            return None;
        }
        let note_ids = self
            .matching_note_ids_for_update_override
            .lock()
            .unwrap()
            .clone()?;
        let value: Box<dyn Any> = Box::new(note_ids);
        value.downcast::<T>().ok().map(|value| *value)
    }
}

#[async_trait::async_trait]
impl StorageBackend for EventStorageBackend {
    async fn session(&self) -> StorageResult<Box<dyn StorageSession>> {
        Ok(Box::new(EventSession {
            inner: self.inner.session().await?,
            fail_repository_calls: self.fail_repository_calls.clone(),
            repository_call_counts: self.repository_call_counts.clone(),
            matching_note_ids_for_update_override: self
                .matching_note_ids_for_update_override
                .clone(),
            noop_set_note_label_ids: self.noop_set_note_label_ids.clone(),
            set_note_label_note_ids: self.set_note_label_note_ids.clone(),
        }))
    }

    async fn begin(&self, mode: TransactionMode) -> StorageResult<Box<dyn StorageTransaction>> {
        if self.fail_begin.swap(false, Ordering::SeqCst) {
            self.events.lock().unwrap().push("begin_failed".into());
            return Err(StorageError::new(
                StorageErrorKind::Operation,
                "controlled begin failure",
            ));
        }
        let transaction = self.inner.begin(mode).await?;
        self.events.lock().unwrap().push("begin".into());
        Ok(Box::new(EventTransaction {
            inner: transaction,
            events: self.events.clone(),
            fail_commit: self.fail_commit.clone(),
            fail_commit_ack: self.fail_commit_ack.clone(),
            fail_rollback: self.fail_rollback.clone(),
            fail_repository_calls: self.fail_repository_calls.clone(),
            repository_call_counts: self.repository_call_counts.clone(),
            matching_note_ids_for_update_override: self
                .matching_note_ids_for_update_override
                .clone(),
            noop_set_note_label_ids: self.noop_set_note_label_ids.clone(),
            set_note_label_note_ids: self.set_note_label_note_ids.clone(),
        }))
    }

    async fn info(&self) -> StorageResult<BackendInfo> {
        self.inner.info().await
    }
}

macro_rules! impl_forward_repository_for {
    ($target:ty, $repository:path { $(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)* }) => {
        #[async_trait::async_trait]
        impl $repository for $target {
            $(
                async fn $name(&self, $($arg: $ty),*) -> StorageResult<$result> {
                    self.fail_if_requested(stringify!($name))?;
                    if let Some(result) = self.repository_override(stringify!($name)) {
                        return Ok(result);
                    }
                    self.inner.$name($($arg),*).await
                }
            )*
        }
    };
}

macro_rules! impl_forward_repository {
    ($repository:path { $(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)* }) => {
        impl_forward_repository_for! {
            EventTransaction, $repository {
                $(fn $name($($arg: $ty),*) -> $result;)*
            }
        }
        impl_forward_repository_for! {
            EventSession, $repository {
                $(fn $name($($arg: $ty),*) -> $result;)*
            }
        }
    };
}

impl_forward_repository! {
    NotesRepository {
        fn all_directories() -> Vec<note_core::Directory>;
        fn note_locations(note_ids: &[String]) -> HashMap<String, note_core::NoteLocation>;
        fn get_sync_note(id: &str) -> Option<note_core::Note>;
        fn list_sync_note_ids(after: Option<&str>, limit: usize) -> Vec<String>;
        fn put_sync_note(note: NewNote<'_>) -> ();
        fn purge_sync_note(id: &str) -> ();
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
        fn get_deleted_note_snapshot(id: &str) -> Option<DeletedNoteSnapshot>;
        fn restore_note(id: &str, expected_revision: i64) -> NoteMutationResult<()>;
        fn permanently_delete_note(id: &str, expected_revision: i64) -> NoteMutationResult<()>;
        fn list_expired_deleted_note_ids(cutoff: i64) -> Vec<String>;
        fn clear_note_search_data(id: &str) -> ();
        fn clear_note_labels(id: &str) -> ();
        fn clear_note_chunk_derived(id: &str, chunk_idx: i64) -> ();
        fn clear_note_chunks_from_derived(id: &str, min_chunk_idx: i64) -> ();
        fn list_notes(
            selectors: &[LabelSelector],
            limit: Option<i64>,
            offset: Option<i64>,
        ) -> Vec<note_core::Note>;
        fn list_all_notes() -> Vec<note_core::Note>;
        fn list_note_summaries(
            selectors: &[LabelSelector],
            limit: Option<i64>,
            offset: Option<i64>,
        ) -> Vec<note_core::NoteListItem>;
        fn list_deleted_note_summaries() -> Vec<note_core::NoteListItem>;
        fn count_notes(selectors: &[LabelSelector]) -> usize;
        fn matching_note_ids(selectors: &[LabelSelector]) -> Vec<String>;
        fn matching_note_ids_for_update(selectors: &[LabelSelector]) -> Vec<String>;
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

macro_rules! impl_forward_label_repository_for {
    ($target:ty, $(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)*) => {
        #[async_trait::async_trait]
        impl LabelRepository for $target {
            $(
                async fn $name(&self, $($arg: $ty),*) -> StorageResult<$result> {
                    self.fail_if_requested(stringify!($name))?;
                    self.inner.$name($($arg),*).await
                }
            )*

            async fn set_note_label(
                &self,
                note_id: &str,
                key: &str,
                value: &str,
            ) -> StorageResult<bool> {
                self.fail_if_requested("set_note_label")?;
                if self.noop_set_note_label_ids.lock().unwrap().contains(note_id) {
                    self.set_note_label_note_ids
                        .lock()
                        .unwrap()
                        .push(note_id.to_string());
                    return Ok(false);
                }
                self.inner.set_note_label(note_id, key, value).await
            }
        }
    };
}

macro_rules! impl_forward_label_repository {
    ($(fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $result:ty;)*) => {
        impl_forward_label_repository_for! {
            EventTransaction,
            $(fn $name($($arg: $ty),*) -> $result;)*
        }
        impl_forward_label_repository_for! {
            EventSession,
            $(fn $name($($arg: $ty),*) -> $result;)*
        }
    };
}

impl_forward_label_repository! {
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
    fn remove_note_label(note_id: &str, key: &str) -> bool;
    fn labels_for_note(note_id: &str) -> Vec<note_core::Label>;
    fn label_note_counts() -> Vec<(String, usize)>;
    fn label_value_counts(keys: &[String]) -> Vec<note_storage::LabelValueCount>;
    fn find_note_with_labels(labels: &[(String, String)]) -> Option<String>;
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
        fn get_sync_record(namespace: &str, key: &str) -> Option<serde_json::Value>;
        fn put_sync_record(namespace: &str, key: &str, value: &serde_json::Value) -> ();
        fn delete_sync_record(namespace: &str, key: &str) -> ();
        fn list_sync_records(namespace: &str, after_key: Option<&str>, limit: usize) -> Vec<(String, serde_json::Value)>;
        fn list_sync_audit_records(after_key: Option<&str>, limit: usize) -> Vec<(String, serde_json::Value)>;
        fn get_system_config() -> note_core::SystemConfig;
        fn set_system_config(config: &note_core::SystemConfig) -> ();
        fn get_embedding_fingerprint() -> Option<String>;
        fn set_embedding_fingerprint(fingerprint: &str) -> ();
    }
}

impl_forward_repository! {
    OrgRepository {
        fn insert_org_workspace(value: NewOrgWorkspace<'_>) -> ();
        fn get_org_workspace(id: note_org::WorkspaceId) -> Option<OrgWorkspace>;
        fn get_org_workspace_by_slug(slug: &str) -> Option<OrgWorkspace>;
        fn list_org_workspaces(include_archived: bool) -> Vec<OrgWorkspace>;
        fn compare_and_swap_org_workspace(
            update: OrgWorkspaceUpdate<'_>,
        ) -> CompareAndSwap<OrgWorkspace>;
        fn insert_org_document(value: NewOrgDocument<'_>) -> ();
        fn get_org_document(id: note_org::DocumentId) -> Option<OrgDocument>;
        fn list_org_documents(
            workspace_id: note_org::WorkspaceId,
        ) -> Vec<OrgDocument>;
        fn compare_and_swap_org_document(
            update: OrgDocumentUpdate<'_>,
        ) -> CompareAndSwap<OrgDocument>;
        fn compare_and_swap_org_document_ownership(
            update: OrgDocumentOwnershipMove,
        ) -> OrgDocumentOwnershipMoveResult;
        fn replace_org_document_projection(
            document_id: note_org::DocumentId,
            items: &[OrgProjectedWorkItem],
        ) -> ();
        fn list_org_document_projection(
            document_id: note_org::DocumentId,
        ) -> Vec<OrgProjectedWorkItem>;
        fn get_org_work_item(
            id: note_org::WorkItemId,
        ) -> Option<OrgProjectedWorkItem>;
        fn list_org_workspace_projection(
            workspace_id: note_org::WorkspaceId,
        ) -> Vec<OrgProjectedWorkItem>;
        fn list_org_work_item_children(
            parent_id: note_org::WorkItemId,
        ) -> Vec<OrgProjectedWorkItem>;
        fn list_org_work_items_linking_note(
            note_id: &str,
        ) -> Vec<OrgProjectedWorkItem>;
        fn rebuild_org_workspace_projection(
            workspace_id: note_org::WorkspaceId,
            items: &[OrgProjectedWorkItem],
        ) -> ();
        fn append_org_event(event: NewOrgEvent<'_>) -> OrgEvent;
        fn append_internal_org_event(event: NewOrgEvent<'_>) -> OrgEvent;
        fn list_org_events(
            workspace_id: note_org::WorkspaceId,
            after_sequence: Option<i64>,
            limit: usize,
        ) -> Vec<OrgEvent>;
        fn list_org_subject_events(
            workspace_id: note_org::WorkspaceId,
            subject_kind: &str,
            subject_id: &str,
            after_sequence: Option<i64>,
            limit: usize,
        ) -> Vec<OrgEvent>;
        fn list_org_global_subject_events(
            subject_kind: &str,
            subject_id: &str,
        ) -> Vec<OrgEvent>;
        fn insert_org_attempt(attempt: NewOrgAttempt<'_>) -> OrgAttempt;
        fn get_org_attempt(id: &str) -> Option<OrgAttempt>;
        fn list_org_attempts(work_item_id: note_org::WorkItemId) -> Vec<OrgAttempt>;
        fn update_org_attempt(
            update: OrgAttemptUpdate<'_>,
        ) -> ConditionalUpdate<OrgAttempt>;
        fn get_open_org_lease_internal(
            work_item_id: note_org::WorkItemId,
        ) -> Option<OrgLease>;
        fn count_active_org_leases(
            workspace_id: note_org::WorkspaceId,
            now: i64,
        ) -> i64;
        fn query_org_operational(
            query: OrgOperationalQuery<'_>,
        ) -> Vec<OrgOperationalRow>;
        fn get_org_workspace_operational_summary(
            workspace_id: note_org::WorkspaceId,
            now: i64,
        ) -> Option<OrgWorkspaceOperationalSummary>;
        fn insert_org_operation(operation: &StoredOrgOperation) -> ();
        fn get_org_operation(
            workspace_id: note_org::WorkspaceId,
            operation_id: &str,
        ) -> Option<StoredOrgOperation>;
    }
}

#[async_trait::async_trait]
impl StorageTransaction for EventTransaction {
    async fn commit(self: Box<Self>) -> StorageResult<()> {
        let Self {
            inner,
            events,
            fail_commit,
            fail_commit_ack,
            fail_rollback: _,
            fail_repository_calls: _,
            repository_call_counts: _,
            matching_note_ids_for_update_override: _,
            noop_set_note_label_ids: _,
            set_note_label_note_ids: _,
        } = *self;
        if fail_commit.swap(false, Ordering::SeqCst) {
            inner.rollback().await?;
            events.lock().unwrap().push("commit_failed".into());
            return Err(StorageError::new(
                StorageErrorKind::Transaction,
                "controlled commit failure",
            ));
        }
        inner.commit().await?;
        if fail_commit_ack.swap(false, Ordering::SeqCst) {
            events.lock().unwrap().push("commit_ack_failed".into());
            return Err(StorageError::new(
                StorageErrorKind::Transaction,
                "sentinel commit acknowledgement failure",
            ));
        }
        events.lock().unwrap().push("commit".into());
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> StorageResult<()> {
        let Self {
            inner,
            events,
            fail_commit: _,
            fail_commit_ack: _,
            fail_rollback,
            fail_repository_calls: _,
            repository_call_counts: _,
            matching_note_ids_for_update_override: _,
            noop_set_note_label_ids: _,
            set_note_label_note_ids: _,
        } = *self;
        if fail_rollback.swap(false, Ordering::SeqCst) {
            events.lock().unwrap().push("rollback_failed".into());
            return Err(StorageError::new(
                StorageErrorKind::Transaction,
                "controlled rollback failure",
            ));
        }
        inner.rollback().await?;
        events.lock().unwrap().push("rollback".into());
        Ok(())
    }
}

pub struct ControlledAttachmentStore {
    backend: Arc<dyn StorageBackend>,
    events: EventLog,
    fail_publish: AtomicBool,
    race_note_on_next_put: Mutex<Option<String>>,
    purge_note_on_next_put: Mutex<Option<String>>,
    read_contents: Mutex<HashMap<(String, String), Vec<u8>>>,
    read_failures: Mutex<HashMap<(String, String), VecDeque<String>>>,
    read_path_races: Mutex<HashMap<(String, String), VecDeque<Vec<(String, String)>>>>,
    object_contents: Mutex<HashMap<String, Vec<u8>>>,
    fail_put_on_call: Mutex<Option<usize>>,
    collision_put_on_call: Mutex<Option<usize>>,
    put_calls: Mutex<usize>,
    corrupt_put_return: AtomicBool,
    fail_delete: AtomicBool,
}

impl ControlledAttachmentStore {
    pub fn new(backend: Arc<dyn StorageBackend>, events: EventLog) -> Self {
        Self {
            backend,
            events,
            fail_publish: AtomicBool::new(false),
            race_note_on_next_put: Mutex::new(None),
            purge_note_on_next_put: Mutex::new(None),
            read_contents: Mutex::new(HashMap::new()),
            read_failures: Mutex::new(HashMap::new()),
            read_path_races: Mutex::new(HashMap::new()),
            object_contents: Mutex::new(HashMap::new()),
            fail_put_on_call: Mutex::new(None),
            collision_put_on_call: Mutex::new(None),
            put_calls: Mutex::new(0),
            corrupt_put_return: AtomicBool::new(false),
            fail_delete: AtomicBool::new(false),
        }
    }

    pub fn fail_publish(&self) {
        self.fail_publish.store(true, Ordering::SeqCst);
    }

    pub fn fail_put_on_call(&self, call: usize) {
        *self.fail_put_on_call.lock().unwrap() = Some(call);
    }

    pub fn collide_put_on_call(&self, call: usize) {
        *self.collision_put_on_call.lock().unwrap() = Some(call);
    }

    pub fn fail_delete_object(&self) {
        self.fail_delete.store(true, Ordering::SeqCst);
    }

    pub fn corrupt_next_put_return(&self) {
        self.corrupt_put_return.store(true, Ordering::SeqCst);
    }

    pub fn set_object_content(&self, object_key: &str, content: &[u8]) {
        self.object_contents
            .lock()
            .unwrap()
            .insert(object_key.to_string(), content.to_vec());
    }

    pub fn has_object(&self, object_key: &str) -> bool {
        self.object_contents
            .lock()
            .unwrap()
            .contains_key(object_key)
    }

    pub fn object_content(&self, object_key: &str) -> Option<Vec<u8>> {
        self.object_contents
            .lock()
            .unwrap()
            .get(object_key)
            .cloned()
    }

    pub fn race_note_on_next_put(&self, note_id: &str) {
        *self.race_note_on_next_put.lock().unwrap() = Some(note_id.to_string());
    }

    pub fn purge_note_on_next_put(&self, note_id: &str) {
        *self.purge_note_on_next_put.lock().unwrap() = Some(note_id.to_string());
    }

    pub fn set_read_content(&self, note_id: &str, path: &str, content: &[u8]) {
        self.read_contents
            .lock()
            .unwrap()
            .insert((note_id.to_string(), path.to_string()), content.to_vec());
    }

    pub fn fail_read_once(&self, note_id: &str, path: &str, message: &str) {
        self.read_failures
            .lock()
            .unwrap()
            .entry((note_id.to_string(), path.to_string()))
            .or_default()
            .push_back(message.to_string());
    }

    pub fn race_attachment_paths_after_read(
        &self,
        note_id: &str,
        path: &str,
        replacements: &[(&str, &str)],
    ) {
        self.read_path_races
            .lock()
            .unwrap()
            .entry((note_id.to_string(), path.to_string()))
            .or_default()
            .push_back(
                replacements
                    .iter()
                    .map(|(attachment_id, path)| (attachment_id.to_string(), path.to_string()))
                    .collect(),
            );
    }
}

#[async_trait::async_trait]
impl AttachmentStore for ControlledAttachmentStore {
    async fn put_immutable(&self, request: PutObjectRequest) -> anyhow::Result<StoredObject> {
        self.events
            .lock()
            .unwrap()
            .push(format!("put_object:{}", request.object_key));
        let call = {
            let mut calls = self.put_calls.lock().unwrap();
            *calls += 1;
            *calls
        };
        if *self.fail_put_on_call.lock().unwrap() == Some(call) {
            anyhow::bail!("controlled immutable put failure");
        }
        if *self.collision_put_on_call.lock().unwrap() == Some(call) {
            self.object_contents
                .lock()
                .unwrap()
                .insert(request.object_key, b"pre-existing collision".to_vec());
            anyhow::bail!("controlled immutable collision");
        }
        self.object_contents
            .lock()
            .unwrap()
            .insert(request.object_key.clone(), request.bytes.clone());
        let raced_note_id = self.race_note_on_next_put.lock().unwrap().take();
        if let Some(note_id) = raced_note_id {
            let session = self.backend.session().await?;
            session
                .insert_note(NewNote {
                    id: &note_id,
                    title: "Raced",
                    content: "Inserted during immutable object publication",
                    attachments: &[],
                    created_at: 1,
                    updated_at: 1,
                    note_revision: 1,
                    deleted_at: None,
                })
                .await?;
            self.events
                .lock()
                .unwrap()
                .push(format!("race_note_on_put:{note_id}"));
        }
        let purged_note_id = self.purge_note_on_next_put.lock().unwrap().take();
        if let Some(note_id) = purged_note_id {
            let transaction = self.backend.begin(TransactionMode::Immediate).await?;
            transaction.purge_sync_note(&note_id).await?;
            transaction.commit().await?;
        }
        let mut stored = StoredObject {
            object_key: request.object_key,
            size_bytes: request.bytes.len() as u64,
            checksum_sha256: request.checksum_sha256,
        };
        if self.corrupt_put_return.swap(false, Ordering::SeqCst) {
            stored.checksum_sha256 = "corrupt-returned-checksum".into();
        }
        Ok(stored)
    }

    async fn read_object(&self, object_key: &str) -> anyhow::Result<Vec<u8>> {
        self.events
            .lock()
            .unwrap()
            .push(format!("read_object:{object_key}"));
        self.object_contents
            .lock()
            .unwrap()
            .get(object_key)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("controlled immutable object not found"))
    }

    async fn delete_object(&self, object_key: &str) -> anyhow::Result<DeleteObjectOutcome> {
        self.events
            .lock()
            .unwrap()
            .push(format!("delete_object:{object_key}"));
        if self.fail_delete.load(Ordering::SeqCst) {
            anyhow::bail!("controlled immutable delete failure");
        }
        Ok(
            if self
                .object_contents
                .lock()
                .unwrap()
                .remove(object_key)
                .is_some()
            {
                DeleteObjectOutcome::Deleted
            } else {
                DeleteObjectOutcome::AlreadyAbsent
            },
        )
    }

    async fn delete_legacy(
        &self,
        note_id: &str,
        user_path: &str,
    ) -> anyhow::Result<DeleteObjectOutcome> {
        self.events
            .lock()
            .unwrap()
            .push(format!("delete_legacy:{note_id}:{user_path}"));
        if self.fail_delete.load(Ordering::SeqCst) {
            anyhow::bail!("controlled legacy delete failure");
        }
        Ok(
            if self
                .read_contents
                .lock()
                .unwrap()
                .remove(&(note_id.to_string(), user_path.to_string()))
                .is_some()
            {
                DeleteObjectOutcome::Deleted
            } else {
                DeleteObjectOutcome::AlreadyAbsent
            },
        )
    }

    async fn read_legacy(&self, note_id: &str, path: &str) -> anyhow::Result<Vec<u8>> {
        self.events
            .lock()
            .unwrap()
            .push(format!("read_legacy:{note_id}:{path}"));
        let key = (note_id.to_string(), path.to_string());
        let content = self
            .read_contents
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let failure = self
            .read_failures
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(VecDeque::pop_front);
        let race = self
            .read_path_races
            .lock()
            .unwrap()
            .get_mut(&key)
            .and_then(VecDeque::pop_front);
        if let Some(replacements) = race {
            let session = self.backend.session().await?;
            if let Some(mut note) = session.get_note(note_id).await? {
                for (attachment_id, replacement_path) in replacements {
                    if let Some(attachment) = note
                        .attachments
                        .iter_mut()
                        .find(|attachment| attachment.id == attachment_id)
                    {
                        attachment.path = replacement_path;
                    }
                }
                session
                    .update_note_attachments(AttachmentMetadataUpdate {
                        id: note_id,
                        expected_revision: note.revision,
                        attachments: &note.attachments,
                        updated_at: note.updated_at.saturating_add(1),
                    })
                    .await?;
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("race_read_paths:{note_id}:{path}"));
            }
        }
        if let Some(message) = failure {
            anyhow::bail!(message);
        }
        Ok(content)
    }

    fn info(&self) -> AttachmentStoreInfo {
        AttachmentStoreInfo {
            engine: "controlled".into(),
            location: None,
        }
    }
}

pub struct EventNotifier {
    events: EventLog,
}

impl EventNotifier {
    pub fn new(events: EventLog) -> Self {
        Self { events }
    }
}

impl EmbeddingJobNotifier for EventNotifier {
    fn wake(&self) {
        self.events.lock().unwrap().push("wake".into());
    }
}
