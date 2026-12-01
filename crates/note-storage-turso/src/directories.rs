use crate::{connection::map_turso_error, TursoSession};
use note_core::{Directory, NoteLocation, ROOT_DIRECTORY_ID};
use note_storage::{StorageError, StorageErrorKind, StorageResult, TransactionMode};
use std::collections::HashMap;

impl TursoSession {
    fn require_directory_write(&self) -> StorageResult<()> {
        if self.transaction_mode == Some(TransactionMode::Immediate) {
            Ok(())
        } else {
            Err(StorageError::new(
                StorageErrorKind::Transaction,
                "directory writes require an immediate transaction",
            ))
        }
    }

    pub(super) async fn all_directories(&self) -> StorageResult<Vec<Directory>> {
        let _operation_guard = self.operation_guard().await;
        let mut rows = self
            .connection
            .query(
                "SELECT id, parent_id, name, description, revision, created_at, updated_at
             FROM note_directories ORDER BY name_key, id",
                (),
            )
            .await
            .map_err(|error| map_turso_error("list directories", error))?;
        let mut directories = Vec::new();
        let decode = |error| map_turso_error("decode directory", error);
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read directories", error))?
        {
            directories.push(Directory {
                id: row.get(0).map_err(decode)?,
                parent_id: row.get(1).map_err(decode)?,
                name: row.get(2).map_err(decode)?,
                description: row.get(3).map_err(decode)?,
                revision: row.get(4).map_err(decode)?,
                created_at: row.get(5).map_err(decode)?,
                updated_at: row.get(6).map_err(decode)?,
            });
        }
        Ok(directories)
    }

    pub(super) async fn insert_directory(&self, directory: &Directory) -> StorageResult<()> {
        self.require_directory_write()?;
        let _operation_guard = self.operation_guard().await;
        self.connection
            .execute(
                "INSERT INTO note_directories
                 (id, parent_id, name, name_key, description, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7)",
                turso::params![
                    directory.id.as_str(),
                    directory.parent_id.as_deref(),
                    directory.name.as_str(),
                    directory.description.as_str(),
                    directory.revision,
                    directory.created_at,
                    directory.updated_at,
                ],
            )
            .await
            .map_err(|error| map_turso_error("insert directory", error))?;
        Ok(())
    }

    pub(super) async fn update_directory(
        &self,
        directory: &Directory,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let _operation_guard = self.operation_guard().await;
        let changed = self
            .connection
            .execute(
                "UPDATE note_directories
             SET parent_id = ?2, name = ?3, name_key = ?3, description = ?4,
                 revision = ?5, updated_at = ?6
             WHERE id = ?1 AND revision = ?7 AND parent_id IS NOT NULL",
                turso::params![
                    directory.id.as_str(),
                    directory.parent_id.as_deref(),
                    directory.name.as_str(),
                    directory.description.as_str(),
                    directory.revision,
                    directory.updated_at,
                    expected_revision,
                ],
            )
            .await
            .map_err(|error| map_turso_error("update directory", error))?;
        Ok(changed == 1)
    }

    pub(super) async fn delete_directory(
        &self,
        id: &str,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let _operation_guard = self.operation_guard().await;
        let changed = self
            .connection
            .execute(
                "DELETE FROM note_directories
             WHERE id = ?1 AND revision = ?2 AND parent_id IS NOT NULL",
                turso::params![id, expected_revision],
            )
            .await
            .map_err(|error| map_turso_error("delete directory", error))?;
        Ok(changed == 1)
    }

    pub(super) async fn note_locations(
        &self,
        note_ids: &[String],
    ) -> StorageResult<HashMap<String, NoteLocation>> {
        if note_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = encode_id_set(note_ids)?;
        let _operation_guard = self.operation_guard().await;
        let mut rows = self
            .connection
            .query(
                "SELECT note_id, directory_id, revision, updated_at
             FROM note_placements WHERE note_id IN (SELECT value FROM json_each(?1))",
                turso::params![ids],
            )
            .await
            .map_err(|error| map_turso_error("list note placements", error))?;
        let mut locations = HashMap::new();
        let decode = |error| map_turso_error("decode note placement", error);
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read note placements", error))?
        {
            locations.insert(
                row.get(0).map_err(decode)?,
                NoteLocation {
                    directory_id: row.get(1).map_err(decode)?,
                    placement_revision: row.get(2).map_err(decode)?,
                    placement_updated_at: Some(row.get(3).map_err(decode)?),
                },
            );
        }
        Ok(locations)
    }

    pub(super) async fn set_note_location(
        &self,
        note_id: &str,
        location: &NoteLocation,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let _operation_guard = self.operation_guard().await;
        let changed = if expected_revision == 0 {
            self.connection
                .execute(
                    "INSERT INTO note_placements (note_id, directory_id, revision, updated_at)
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT (note_id) DO NOTHING",
                    turso::params![
                        note_id,
                        location.directory_id.as_str(),
                        location.placement_revision,
                        location.placement_updated_at
                    ],
                )
                .await
        } else {
            self.connection
                .execute(
                    "UPDATE note_placements SET directory_id = ?2, revision = ?3, updated_at = ?4
                 WHERE note_id = ?1 AND revision = ?5",
                    turso::params![
                        note_id,
                        location.directory_id.as_str(),
                        location.placement_revision,
                        location.placement_updated_at,
                        expected_revision
                    ],
                )
                .await
        }
        .map_err(|error| map_turso_error("set note placement", error))?;
        Ok(changed == 1)
    }

    pub(super) async fn directory_note_counts(
        &self,
        directory_id: &str,
    ) -> StorageResult<(usize, usize)> {
        let _operation_guard = self.operation_guard().await;
        let mut rows = self.connection.query(
            "SELECT COUNT(CASE WHEN deleted_at IS NULL THEN 1 END), COUNT(deleted_at)
             FROM (
                 SELECT n.deleted_at FROM note_placements p JOIN notes n ON n.id = p.note_id
                 WHERE p.directory_id = ?1
                 UNION ALL
                 SELECT n.deleted_at FROM notes n
                 WHERE ?1 = ?2 AND NOT EXISTS (SELECT 1 FROM note_placements p WHERE p.note_id = n.id)
             ) AS direct_notes",
            turso::params![directory_id, ROOT_DIRECTORY_ID],
        ).await.map_err(|error| map_turso_error("count directory notes", error))?;
        let row = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read directory note counts", error))?
            .ok_or_else(|| {
                StorageError::new(StorageErrorKind::Operation, "directory note count missing")
            })?;
        let decode = |error| map_turso_error("decode directory note count", error);
        Ok((
            row.get::<i64>(0).map_err(decode)? as usize,
            row.get::<i64>(1).map_err(decode)? as usize,
        ))
    }

    pub(super) async fn directory_note_ids(
        &self,
        directory_ids: &[String],
    ) -> StorageResult<Vec<String>> {
        if directory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let include_root = directory_ids.iter().any(|id| id == ROOT_DIRECTORY_ID);
        let ids = encode_id_set(directory_ids)?;
        let _operation_guard = self.operation_guard().await;
        let mut rows = self
            .connection
            .query(
                "SELECT n.id FROM note_placements p JOIN notes n ON n.id = p.note_id
             WHERE n.deleted_at IS NULL AND p.directory_id IN (SELECT value FROM json_each(?1))
             UNION ALL
             SELECT n.id FROM notes n
             WHERE n.deleted_at IS NULL AND ?2 = 1
               AND NOT EXISTS (SELECT 1 FROM note_placements p WHERE p.note_id = n.id)
             ORDER BY id",
                turso::params![ids, i64::from(include_root)],
            )
            .await
            .map_err(|error| map_turso_error("query directory note IDs", error))?;
        let mut ids = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read directory note IDs", error))?
        {
            ids.push(
                row.get(0)
                    .map_err(|error| map_turso_error("decode directory note ID", error))?,
            );
        }
        Ok(ids)
    }
}

pub(super) fn encode_id_set(ids: &[String]) -> StorageResult<String> {
    serde_json::to_string(ids).map_err(|error| {
        StorageError::with_source(
            StorageErrorKind::Operation,
            "serialize directory query IDs",
            error,
        )
    })
}
