use crate::{finish_transaction, normalized_list_limit, normalized_list_offset, Context};
use note_core::{
    normalize_directory_name, Directory, DirectoryBreadcrumb, DirectoryScope, DirectoryTree,
    DirectoryTreeError, NoteListItem, NoteLocation, ROOT_DIRECTORY_ID,
};
use note_storage::{StorageError, StorageErrorKind, StorageSession, TransactionMode};
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashSet, fmt};
use uuid::Uuid;

#[derive(Debug)]
pub enum DirectoryError {
    InvalidRequest(String),
    MissingNote(String),
    MissingDirectory(String),
    StaleDirectory {
        id: String,
        expected: i64,
        current: i64,
    },
    StalePlacement {
        id: String,
        expected: i64,
        current: i64,
    },
    NameConflict {
        parent_id: String,
        name: String,
    },
    Cycle,
    Depth,
    NotEmpty {
        id: String,
        children: usize,
        active: usize,
        trashed: usize,
    },
    ProtectedRoot,
}

impl DirectoryError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest(_) => "invalid_directory_request",
            Self::MissingNote(_) => "note_not_found",
            Self::MissingDirectory(_) => "directory_not_found",
            Self::StaleDirectory { .. } => "stale_directory_revision",
            Self::StalePlacement { .. } => "stale_placement_revision",
            Self::NameConflict { .. } => "directory_name_conflict",
            Self::Cycle => "directory_cycle",
            Self::Depth => "directory_depth_exceeded",
            Self::NotEmpty { .. } => "directory_not_empty",
            Self::ProtectedRoot => "protected_root_directory",
        }
    }

    pub fn status(&self) -> u16 {
        match self {
            Self::InvalidRequest(_) => 400,
            Self::MissingNote(_) | Self::MissingDirectory(_) => 404,
            _ => 409,
        }
    }

    pub fn details(&self) -> Value {
        match self {
            Self::MissingNote(id) => json!({"note_id": id}),
            Self::MissingDirectory(id) => json!({"directory_id": id}),
            Self::StaleDirectory {
                id,
                expected,
                current,
            } => {
                json!({"directory_id": id, "expected_revision": expected, "current_revision": current})
            }
            Self::StalePlacement {
                id,
                expected,
                current,
            } => {
                json!({"note_id": id, "expected_placement_revision": expected, "current_placement_revision": current})
            }
            Self::NameConflict { parent_id, name } => json!({"parent_id": parent_id, "name": name}),
            Self::NotEmpty {
                id,
                children,
                active,
                trashed,
            } => json!({
                "directory_id": id,
                "child_directory_count": children,
                "active_note_count": active,
                "trashed_note_count": trashed,
            }),
            _ => json!({}),
        }
    }
}

impl fmt::Display for DirectoryError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(message) => out.write_str(message),
            Self::MissingNote(id) => write!(out, "Note {id} was not found"),
            Self::MissingDirectory(id) => write!(out, "Directory {id} was not found"),
            Self::StaleDirectory { .. } => out.write_str("The directory has changed. Reload it and confirm the change again."),
            Self::StalePlacement { .. } => out.write_str("The note's directory has changed. Reload its location and confirm the move again."),
            Self::NameConflict { name, .. } => write!(out, "A directory named {name} already exists here"),
            Self::Cycle => out.write_str("A directory cannot be moved into itself or one of its descendants"),
            Self::Depth => out.write_str("The directory tree cannot exceed 64 levels"),
            Self::NotEmpty { children, active, trashed, .. } => write!(out, "Move {children} child directories, {active} active notes and {trashed} trashed notes before deleting this directory"),
            Self::ProtectedRoot => out.write_str("The system root cannot be modified or deleted"),
        }
    }
}

impl std::error::Error for DirectoryError {}

#[derive(Debug, Clone)]
pub struct Located<T> {
    pub note: T,
    pub location: NoteLocation,
}

pub struct DirectoryList {
    pub directories: Vec<Directory>,
    pub total: usize,
    pub root_directory_id: &'static str,
}

pub struct DirectoryOverview {
    pub directory: Directory,
    pub breadcrumbs: Vec<DirectoryBreadcrumb>,
    pub directories: Vec<Directory>,
    pub directory_total: usize,
    pub notes: Vec<Located<NoteListItem>>,
    pub active_note_count: usize,
    pub trashed_note_count: usize,
    pub root_directory_id: &'static str,
}

#[derive(Debug, Default)]
pub struct DirectoryOverviewOptions {
    pub directory_limit: Option<i64>,
    pub directory_offset: Option<i64>,
    pub note_limit: Option<i64>,
    pub note_offset: Option<i64>,
}

pub struct CreateDirectoryInput {
    pub parent_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
}

pub struct PatchDirectoryInput {
    pub expected_revision: i64,
    pub name: Option<String>,
    pub description: Option<String>,
    pub parent_id: Option<String>,
}

pub struct MoveNoteEntry {
    pub note_id: String,
    pub expected_placement_revision: i64,
}

#[derive(Serialize, Debug)]
pub struct MovedNote {
    pub note_id: String,
    #[serde(flatten)]
    pub location: NoteLocation,
}

pub fn parse_directory_scope(
    scope: Option<&str>,
    directory_id: Option<String>,
    recursive: Option<bool>,
) -> Result<DirectoryScope, DirectoryError> {
    match (scope.unwrap_or("all"), directory_id, recursive) {
        ("all", None, None) => Ok(DirectoryScope::All),
        ("unfiled", None, None) => Ok(DirectoryScope::Unfiled),
        ("directory", Some(id), recursive) => Ok(DirectoryScope::Directory {
            id: validate_directory_id(&id)?,
            recursive: recursive.unwrap_or(false),
        }),
        _ => Err(DirectoryError::InvalidRequest(
            "Use scope all or unfiled alone, or scope directory with directory_id and optional recursive"
                .into(),
        )),
    }
}

pub(crate) fn validate_directory_id(id: &str) -> Result<String, DirectoryError> {
    Uuid::parse_str(id)
        .map(|id| id.to_string())
        .map_err(|_| DirectoryError::InvalidRequest("Directory IDs must be UUIDs".into()))
}

pub(crate) fn validated_directory_name(name: &str) -> Result<String, DirectoryError> {
    normalize_directory_name(name).map_err(|_| {
        DirectoryError::InvalidRequest(
            "Directory names must have 1 to 128 characters and cannot be ., .., or contain path separators or control characters".into(),
        )
    })
}

pub(crate) async fn load_directory_tree(
    session: &dyn StorageSession,
) -> anyhow::Result<DirectoryTree> {
    DirectoryTree::new(session.all_directories().await?).map_err(|error| {
        StorageError::new(
            StorageErrorKind::Corrupt,
            format!("invalid stored directory tree: {error:?}"),
        )
        .into()
    })
}

fn require_directory<'a>(
    tree: &'a DirectoryTree,
    id: &str,
) -> Result<&'a Directory, DirectoryError> {
    tree.get(id)
        .ok_or_else(|| DirectoryError::MissingDirectory(id.to_owned()))
}

fn validate_position(
    tree: &DirectoryTree,
    id: Option<&str>,
    parent_id: &str,
    name: &str,
) -> Result<(), DirectoryError> {
    tree.validate_position(id, parent_id, name)
        .map_err(|error| match error {
            DirectoryTreeError::Cycle => DirectoryError::Cycle,
            DirectoryTreeError::Depth => DirectoryError::Depth,
            DirectoryTreeError::NameConflict => DirectoryError::NameConflict {
                parent_id: parent_id.to_owned(),
                name: name.to_owned(),
            },
            _ => DirectoryError::MissingDirectory(parent_id.to_owned()),
        })
}

fn check_directory_revision(directory: &Directory, expected: i64) -> Result<(), DirectoryError> {
    if expected != directory.revision {
        return Err(DirectoryError::StaleDirectory {
            id: directory.id.clone(),
            expected,
            current: directory.revision,
        });
    }
    Ok(())
}

fn mutable_directory(id: &str, expected: i64) -> Result<String, DirectoryError> {
    let id = validate_directory_id(id)?;
    if id == ROOT_DIRECTORY_ID {
        return Err(DirectoryError::ProtectedRoot);
    }
    if expected < 1 {
        return Err(DirectoryError::InvalidRequest(
            "Expected directory revision must be positive".into(),
        ));
    }
    Ok(id)
}

fn validate_page(limit: Option<i64>, offset: Option<i64>) -> Result<(), DirectoryError> {
    if limit.is_some_and(|limit| !(0..=crate::MAX_LIST_LIMIT).contains(&limit))
        || offset.is_some_and(|offset| offset < 0)
    {
        return Err(DirectoryError::InvalidRequest(
            "Page limits must be between 0 and 1000 and offsets must be nonnegative".into(),
        ));
    }
    Ok(())
}

fn child_page(
    tree: &DirectoryTree,
    id: &str,
    limit: Option<i64>,
    offset: Option<i64>,
) -> (Vec<Directory>, usize) {
    let ids = tree.child_ids(id);
    let directories = ids
        .iter()
        .skip(normalized_list_offset(offset) as usize)
        .take(normalized_list_limit(Some(limit.unwrap_or(20))) as usize)
        .filter_map(|id| tree.get(id).cloned())
        .collect();
    (directories, ids.len())
}

pub async fn list_directories(
    ctx: &Context,
    parent_id: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> anyhow::Result<DirectoryList> {
    validate_page(limit, offset)?;
    let id = validate_directory_id(parent_id.as_deref().unwrap_or(ROOT_DIRECTORY_ID))?;
    let session = ctx.storage().session().await?;
    let tree = load_directory_tree(session.as_ref()).await?;
    require_directory(&tree, &id)?;
    let (directories, total) = child_page(&tree, &id, limit, offset);
    Ok(DirectoryList {
        directories,
        total,
        root_directory_id: ROOT_DIRECTORY_ID,
    })
}

pub async fn get_directory(
    ctx: &Context,
    id: &str,
    options: DirectoryOverviewOptions,
) -> anyhow::Result<DirectoryOverview> {
    validate_page(options.directory_limit, options.directory_offset)?;
    validate_page(options.note_limit, options.note_offset)?;
    let id = validate_directory_id(id)?;
    let transaction = ctx.storage().begin(TransactionMode::Snapshot).await?;
    let result = async {
        let tree = load_directory_tree(transaction.as_ref()).await?;
        let directory = require_directory(&tree, &id)?.clone();
        let breadcrumbs = tree.breadcrumbs(&id);
        let (directories, directory_total) = child_page(
            &tree,
            &id,
            options.directory_limit,
            options.directory_offset,
        );
        let ids = [id];
        let note_ids = transaction.directory_note_ids(&ids).await?;
        let notes = transaction
            .note_summaries_by_ids(
                &note_ids,
                Some(normalized_list_limit(options.note_limit)),
                Some(normalized_list_offset(options.note_offset)),
            )
            .await?;
        let notes = locate_summaries(transaction.as_ref(), notes).await?;
        let (active_note_count, trashed_note_count) =
            transaction.directory_note_counts(&ids[0]).await?;
        Ok(DirectoryOverview {
            directory,
            breadcrumbs,
            directories,
            directory_total,
            notes,
            active_note_count,
            trashed_note_count,
            root_directory_id: ROOT_DIRECTORY_ID,
        })
    }
    .await;
    finish_transaction(transaction, result).await
}

pub async fn create_directory(
    ctx: &Context,
    input: CreateDirectoryInput,
) -> anyhow::Result<Directory> {
    let parent_id = validate_directory_id(input.parent_id.as_deref().unwrap_or(ROOT_DIRECTORY_ID))?;
    let name = validated_directory_name(&input.name)?;
    let transaction = ctx.storage().begin(TransactionMode::Immediate).await?;
    let result = async {
        let tree = load_directory_tree(transaction.as_ref()).await?;
        validate_position(&tree, None, &parent_id, &name)?;
        let now = chrono::Utc::now().timestamp();
        let directory = Directory {
            id: Uuid::new_v4().to_string(),
            parent_id: Some(parent_id),
            name,
            description: input.description.unwrap_or_default(),
            revision: 1,
            created_at: now,
            updated_at: now,
        };
        transaction.insert_directory(&directory).await?;
        Ok(directory)
    }
    .await;
    let directory = finish_transaction(transaction, result).await?;
    ctx.notify_directory_mutated();
    Ok(directory)
}

pub async fn patch_directory(
    ctx: &Context,
    id: &str,
    input: PatchDirectoryInput,
) -> anyhow::Result<Directory> {
    let id = mutable_directory(id, input.expected_revision)?;
    let name = input
        .name
        .as_deref()
        .map(validated_directory_name)
        .transpose()?;
    let parent = input
        .parent_id
        .as_deref()
        .map(validate_directory_id)
        .transpose()?;
    let transaction = ctx.storage().begin(TransactionMode::Immediate).await?;
    let result = async {
        let tree = load_directory_tree(transaction.as_ref()).await?;
        let original = require_directory(&tree, &id)?;
        check_directory_revision(original, input.expected_revision)?;
        let mut directory = original.clone();
        directory.parent_id = parent.or(directory.parent_id);
        directory.name = name.unwrap_or(directory.name);
        directory.description = input.description.unwrap_or(directory.description);
        if directory == *original {
            return Ok((directory, false));
        }
        let parent_id = directory
            .parent_id
            .as_deref()
            .expect("validated non-root directory");
        validate_position(&tree, Some(&id), parent_id, &directory.name)?;
        directory.revision += 1;
        directory.updated_at = chrono::Utc::now().timestamp();
        if !transaction
            .update_directory(&directory, input.expected_revision)
            .await?
        {
            return Err(unexpected_cas());
        }
        Ok((directory, true))
    }
    .await;
    let (directory, changed) = finish_transaction(transaction, result).await?;
    if changed {
        ctx.notify_directory_mutated();
    }
    Ok(directory)
}

pub async fn delete_directory(
    ctx: &Context,
    id: &str,
    expected_revision: i64,
) -> anyhow::Result<()> {
    let id = mutable_directory(id, expected_revision)?;
    let transaction = ctx.storage().begin(TransactionMode::Immediate).await?;
    let result = async {
        let tree = load_directory_tree(transaction.as_ref()).await?;
        check_directory_revision(require_directory(&tree, &id)?, expected_revision)?;
        let children = tree.child_ids(&id).len();
        let (active, trashed) = transaction.directory_note_counts(&id).await?;
        if children > 0 || active > 0 || trashed > 0 {
            return Err(DirectoryError::NotEmpty {
                id,
                children,
                active,
                trashed,
            }
            .into());
        }
        if !transaction.delete_directory(&id, expected_revision).await? {
            return Err(unexpected_cas());
        }
        Ok(())
    }
    .await;
    finish_transaction(transaction, result).await?;
    ctx.notify_directory_mutated();
    Ok(())
}

pub async fn move_notes(
    ctx: &Context,
    directory_id: &str,
    entries: Vec<MoveNoteEntry>,
) -> anyhow::Result<Vec<MovedNote>> {
    let directory_id = validate_directory_id(directory_id)?;
    let mut ids = HashSet::new();
    if entries.is_empty()
        || entries.len() > 100
        || entries.iter().any(|entry| {
            entry.note_id.is_empty()
                || !ids.insert(entry.note_id.as_str())
                || entry.expected_placement_revision < 0
        })
    {
        return Err(DirectoryError::InvalidRequest(
            "Supply 1 to 100 distinct note IDs and a nonnegative expected placement revision for each".into(),
        ).into());
    }

    let transaction = ctx.storage().begin(TransactionMode::Immediate).await?;
    let result = async {
        ensure_directory_exists(transaction.as_ref(), &directory_id).await?;
        let ids = entries
            .iter()
            .map(|entry| entry.note_id.clone())
            .collect::<Vec<_>>();
        let mut locations = transaction.note_locations(&ids).await?;
        let now = chrono::Utc::now().timestamp();
        let mut moved = Vec::with_capacity(entries.len());
        let mut changed = false;
        for entry in entries {
            let id = entry.note_id;
            if !transaction.note_exists(&id).await? {
                return Err(DirectoryError::MissingNote(id).into());
            }
            let mut location = locations.remove(&id).unwrap_or_default();
            let expected = entry.expected_placement_revision;
            if expected != location.placement_revision {
                return Err(DirectoryError::StalePlacement {
                    id,
                    expected,
                    current: location.placement_revision,
                }
                .into());
            }
            if location.directory_id != directory_id {
                location = NoteLocation {
                    directory_id: directory_id.clone(),
                    placement_revision: expected + 1,
                    placement_updated_at: Some(now),
                };
                if !transaction
                    .set_note_location(&id, &location, expected)
                    .await?
                {
                    return Err(unexpected_cas());
                }
                changed = true;
            }
            moved.push(MovedNote {
                note_id: id,
                location,
            });
        }
        Ok((moved, changed))
    }
    .await;
    let (moved, changed) = finish_transaction(transaction, result).await?;
    if changed {
        ctx.notify_directory_mutated();
    }
    Ok(moved)
}

pub(crate) async fn ensure_directory_exists(
    session: &dyn StorageSession,
    id: &str,
) -> anyhow::Result<()> {
    let tree = load_directory_tree(session).await?;
    require_directory(&tree, id)?;
    Ok(())
}

pub(crate) fn unexpected_cas() -> anyhow::Error {
    StorageError::new(
        StorageErrorKind::Conflict,
        "directory state changed inside a serialized write transaction",
    )
    .into()
}

pub(crate) async fn scope_directory_ids(
    session: &dyn StorageSession,
    scope: DirectoryScope,
) -> anyhow::Result<Option<Vec<String>>> {
    let ids = match scope {
        DirectoryScope::All => return Ok(None),
        DirectoryScope::Unfiled => vec![ROOT_DIRECTORY_ID.to_owned()],
        DirectoryScope::Directory { id, recursive } => {
            let id = validate_directory_id(&id)?;
            let tree = load_directory_tree(session).await?;
            require_directory(&tree, &id)?;
            if !recursive {
                vec![id]
            } else if id == ROOT_DIRECTORY_ID {
                return Ok(None);
            } else {
                tree.subtree_ids(&id)
            }
        }
    };
    Ok(Some(ids))
}

pub(crate) async fn locate_summaries(
    session: &dyn StorageSession,
    notes: Vec<NoteListItem>,
) -> anyhow::Result<Vec<Located<NoteListItem>>> {
    let ids = notes.iter().map(|note| note.id.clone()).collect::<Vec<_>>();
    let mut locations = session.note_locations(&ids).await?;
    Ok(notes
        .into_iter()
        .map(|note| Located {
            location: locations.remove(&note.id).unwrap_or_default(),
            note,
        })
        .collect())
}
