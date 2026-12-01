use crate::{connection::map_sqlx_error, PgSession};
use note_core::{Directory, NoteLocation, ROOT_DIRECTORY_ID};
use note_storage::{StorageError, StorageErrorKind, StorageResult};
use std::collections::HashMap;

type DirectoryRow = (String, Option<String>, String, String, i64, i64, i64);

impl PgSession {
    fn require_directory_write(&self) -> StorageResult<()> {
        if self.is_immediate_transaction() {
            Ok(())
        } else {
            Err(StorageError::new(
                StorageErrorKind::Transaction,
                "directory writes require an immediate transaction",
            ))
        }
    }

    pub(super) async fn all_directories(&self) -> StorageResult<Vec<Directory>> {
        let mut connection = self.connection().await?;
        let rows = sqlx::query_as::<_, DirectoryRow>(
            "SELECT id, parent_id, name, description, revision, created_at, updated_at
             FROM note_directories ORDER BY name_key, id",
        )
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("list directories", error))?;
        Ok(rows
            .into_iter()
            .map(
                |(id, parent_id, name, description, revision, created_at, updated_at)| Directory {
                    id,
                    parent_id,
                    name,
                    description,
                    revision,
                    created_at,
                    updated_at,
                },
            )
            .collect())
    }

    pub(super) async fn insert_directory(&self, directory: &Directory) -> StorageResult<()> {
        self.require_directory_write()?;
        let mut connection = self.connection().await?;
        sqlx::query(
            "INSERT INTO note_directories
                 (id, parent_id, name, name_key, description, revision, created_at, updated_at)
             VALUES ($1, $2, $3, $3, $4, $5, $6, $7)",
        )
        .bind(&directory.id)
        .bind(&directory.parent_id)
        .bind(&directory.name)
        .bind(&directory.description)
        .bind(directory.revision)
        .bind(directory.created_at)
        .bind(directory.updated_at)
        .execute(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("insert directory", error))?;
        Ok(())
    }

    pub(super) async fn update_directory(
        &self,
        directory: &Directory,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let mut connection = self.connection().await?;
        let result = sqlx::query(
            "UPDATE note_directories
             SET parent_id = $2, name = $3, name_key = $3, description = $4,
                 revision = $5, updated_at = $6
             WHERE id = $1 AND revision = $7 AND parent_id IS NOT NULL",
        )
        .bind(&directory.id)
        .bind(&directory.parent_id)
        .bind(&directory.name)
        .bind(&directory.description)
        .bind(directory.revision)
        .bind(directory.updated_at)
        .bind(expected_revision)
        .execute(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("update directory", error))?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn delete_directory(
        &self,
        id: &str,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let mut connection = self.connection().await?;
        let result = sqlx::query(
            "DELETE FROM note_directories
             WHERE id = $1 AND revision = $2 AND parent_id IS NOT NULL",
        )
        .bind(id)
        .bind(expected_revision)
        .execute(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("delete directory", error))?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn note_locations(
        &self,
        note_ids: &[String],
    ) -> StorageResult<HashMap<String, NoteLocation>> {
        if note_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut connection = self.connection().await?;
        let rows = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT note_id, directory_id, revision, updated_at
             FROM note_placements WHERE note_id = ANY($1)",
        )
        .bind(note_ids)
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("list note placements", error))?;
        Ok(rows
            .into_iter()
            .map(|(note_id, directory_id, revision, updated_at)| {
                (
                    note_id,
                    NoteLocation {
                        directory_id,
                        placement_revision: revision,
                        placement_updated_at: Some(updated_at),
                    },
                )
            })
            .collect())
    }

    pub(super) async fn set_note_location(
        &self,
        note_id: &str,
        location: &NoteLocation,
        expected_revision: i64,
    ) -> StorageResult<bool> {
        self.require_directory_write()?;
        let mut connection = self.connection().await?;
        let result = if expected_revision == 0 {
            sqlx::query(
                "INSERT INTO note_placements (note_id, directory_id, revision, updated_at)
                 VALUES ($1, $2, $3, $4) ON CONFLICT (note_id) DO NOTHING",
            )
            .bind(note_id)
            .bind(&location.directory_id)
            .bind(location.placement_revision)
            .bind(location.placement_updated_at)
            .execute(&mut *connection)
            .await
        } else {
            sqlx::query(
                "UPDATE note_placements SET directory_id = $2, revision = $3, updated_at = $4
                 WHERE note_id = $1 AND revision = $5",
            )
            .bind(note_id)
            .bind(&location.directory_id)
            .bind(location.placement_revision)
            .bind(location.placement_updated_at)
            .bind(expected_revision)
            .execute(&mut *connection)
            .await
        }
        .map_err(|error| map_sqlx_error("set note placement", error))?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn directory_note_counts(
        &self,
        directory_id: &str,
    ) -> StorageResult<(usize, usize)> {
        let mut connection = self.connection().await?;
        let (active, deleted) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT COUNT(*) FILTER (WHERE deleted_at IS NULL), COUNT(deleted_at)
             FROM (
                 SELECT n.deleted_at FROM note_placements p JOIN notes n ON n.id = p.note_id
                 WHERE p.directory_id = $1
                 UNION ALL
                 SELECT n.deleted_at FROM notes n
                 WHERE $1 = $2 AND NOT EXISTS (SELECT 1 FROM note_placements p WHERE p.note_id = n.id)
             ) AS direct_notes",
        )
        .bind(directory_id)
        .bind(ROOT_DIRECTORY_ID)
        .fetch_one(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("count directory notes", error))?;
        Ok((active as usize, deleted as usize))
    }

    pub(super) async fn directory_note_ids(
        &self,
        directory_ids: &[String],
    ) -> StorageResult<Vec<String>> {
        if directory_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut connection = self.connection().await?;
        sqlx::query_scalar(
            "SELECT n.id FROM note_placements p JOIN notes n ON n.id = p.note_id
             WHERE n.deleted_at IS NULL AND p.directory_id = ANY($1)
             UNION ALL
             SELECT n.id FROM notes n
             WHERE n.deleted_at IS NULL AND $2 = ANY($1)
               AND NOT EXISTS (SELECT 1 FROM note_placements p WHERE p.note_id = n.id)
             ORDER BY id",
        )
        .bind(directory_ids)
        .bind(ROOT_DIRECTORY_ID)
        .fetch_all(&mut *connection)
        .await
        .map_err(|error| map_sqlx_error("query directory note IDs", error))
    }
}
