use crate::connection::map_turso_error;
use crate::TursoSession;
use note_core::{Label, LabelKey, LabelValueType};
use note_storage::{
    LabelRepository, LabelValueCount, StorageError, StorageErrorKind, StorageResult,
};
use std::collections::HashMap;
use std::str::FromStr;

#[async_trait::async_trait]
impl LabelRepository for TursoSession {
    async fn insert_label_key(&self, key: &str, description: &str) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        insert_label_key_with_type_unlocked(self, key, description, LabelValueType::Text).await
    }

    async fn insert_label_key_if_missing(&self, key: &str, description: &str) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        self.connection
            .execute(
                "INSERT INTO label_keys (key, description, value_type) VALUES (?1, ?2, 'text')
                 ON CONFLICT(key) DO NOTHING",
                turso::params![key, description],
            )
            .await
            .map_err(|error| map_turso_error("insert missing label key", error))?;
        Ok(())
    }

    async fn insert_label_key_with_type(
        &self,
        key: &str,
        description: &str,
        value_type: LabelValueType,
    ) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        insert_label_key_with_type_unlocked(self, key, description, value_type).await
    }

    async fn list_label_keys(&self) -> StorageResult<Vec<LabelKey>> {
        let _operation_guard = self.operation_guard().await;
        let mut rows = self
            .connection
            .query(
                "SELECT key, description, value_type FROM label_keys ORDER BY key",
                (),
            )
            .await
            .map_err(|error| map_turso_error("query label keys", error))?;
        let mut keys = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read label keys", error))?
        {
            let value_type = row
                .get::<String>(2)
                .map_err(|error| map_turso_error("decode label key value type", error))?;
            keys.push(LabelKey {
                key: row
                    .get::<String>(0)
                    .map_err(|error| map_turso_error("decode label key", error))?,
                description: row
                    .get::<String>(1)
                    .map_err(|error| map_turso_error("decode label key description", error))?,
                value_type: parse_value_type(&value_type)?,
            });
        }
        Ok(keys)
    }

    async fn update_label_key(&self, key: &str, description: &str) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        self.connection
            .execute(
                "UPDATE label_keys SET description = ?2 WHERE key = ?1",
                turso::params![key, description],
            )
            .await
            .map_err(|error| map_turso_error("update label key", error))?;
        Ok(())
    }

    async fn update_label_key_with_type(
        &self,
        key: &str,
        description: &str,
        value_type: LabelValueType,
    ) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        self.connection
            .execute(
                "UPDATE label_keys SET description = ?2, value_type = ?3 WHERE key = ?1",
                turso::params![key, description, value_type.as_str()],
            )
            .await
            .map_err(|error| map_turso_error("update label key and type", error))?;
        Ok(())
    }

    async fn delete_label_key(&self, key: &str) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        self.connection
            .execute("DELETE FROM label_keys WHERE key = ?1", turso::params![key])
            .await
            .map_err(|error| map_turso_error("delete label key", error))?;
        Ok(())
    }

    async fn delete_unused_label_keys(&self, protected_keys: &[String]) -> StorageResult<u64> {
        let _operation_guard = self.operation_guard().await;
        let protected_keys = serde_json::json!(protected_keys).to_string();
        self.connection
            .execute(
                "DELETE FROM label_keys
                 WHERE key NOT IN (SELECT value FROM json_each(?1))
                   AND NOT EXISTS (
                       SELECT 1 FROM note_labels WHERE label_key_id = label_keys.id
                   )",
                turso::params![protected_keys],
            )
            .await
            .map_err(|error| map_turso_error("delete unused label keys", error))
    }

    async fn attach_label(&self, note_id: &str, key: &str, value: &str) -> StorageResult<()> {
        let _operation_guard = self.operation_guard().await;
        let label_key_id = label_key_id_for_note_label_unlocked(self, key).await?;

        self.connection
            .execute(
                "INSERT INTO note_labels (note_id, label_key_id, value) VALUES (?1, ?2, ?3)",
                turso::params![note_id, label_key_id, value],
            )
            .await
            .map_err(|error| map_turso_error("attach label", error))?;
        Ok(())
    }

    async fn set_note_label(&self, note_id: &str, key: &str, value: &str) -> StorageResult<bool> {
        let _operation_guard = self.operation_guard().await;
        let label_key_id = label_key_id_for_note_label_unlocked(self, key).await?;
        let affected = self
            .connection
            .execute(
                "INSERT INTO note_labels (note_id, label_key_id, value)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(note_id, label_key_id) DO UPDATE
                 SET value = excluded.value
                 WHERE note_labels.value != excluded.value",
                turso::params![note_id, label_key_id, value],
            )
            .await
            .map_err(|error| map_turso_error("set note label", error))?;
        Ok(affected > 0)
    }

    async fn remove_note_label(&self, note_id: &str, key: &str) -> StorageResult<bool> {
        let _operation_guard = self.operation_guard().await;
        let affected = self
            .connection
            .execute(
                "DELETE FROM note_labels
                 WHERE note_id = ?1
                   AND label_key_id = (SELECT id FROM label_keys WHERE key = ?2)",
                turso::params![note_id, key],
            )
            .await
            .map_err(|error| map_turso_error("remove note label", error))?;
        Ok(affected > 0)
    }

    async fn labels_for_note(&self, note_id: &str) -> StorageResult<Vec<Label>> {
        let _operation_guard = self.operation_guard().await;
        labels_for_note_unlocked(self, note_id).await
    }

    async fn label_note_counts(&self) -> StorageResult<Vec<(String, usize)>> {
        let _operation_guard = self.operation_guard().await;
        let mut rows = self
            .connection
            .query(
                "SELECT lk.key, COUNT(n.id)
                 FROM label_keys lk
                 LEFT JOIN note_labels nl ON nl.label_key_id = lk.id
                 LEFT JOIN notes n ON n.id = nl.note_id AND n.deleted_at IS NULL
                 GROUP BY lk.id, lk.key
                 ORDER BY lk.key",
                (),
            )
            .await
            .map_err(|error| map_turso_error("query label note counts", error))?;
        let mut counts = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read label note counts", error))?
        {
            let key = row
                .get::<String>(0)
                .map_err(|error| map_turso_error("decode counted label key", error))?;
            let count = row
                .get::<i64>(1)
                .map_err(|error| map_turso_error("decode label note count", error))?;
            counts.push((key, checked_label_count(count)?));
        }
        Ok(counts)
    }

    async fn label_value_counts(&self, keys: &[String]) -> StorageResult<Vec<LabelValueCount>> {
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let _operation_guard = self.operation_guard().await;
        let placeholders = (1..=keys.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT lk.key, nl.value, COUNT(n.id)
             FROM label_keys lk
             JOIN note_labels nl ON nl.label_key_id = lk.id
             JOIN notes n ON n.id = nl.note_id AND n.deleted_at IS NULL
             WHERE lk.key IN ({placeholders})
             GROUP BY lk.key, nl.value
             ORDER BY lk.key COLLATE BINARY, COUNT(n.id) DESC, nl.value COLLATE BINARY"
        );
        let params = keys
            .iter()
            .cloned()
            .map(turso::Value::from)
            .collect::<Vec<_>>();
        let mut rows = self
            .connection
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|error| map_turso_error("query label value counts", error))?;
        let mut counts = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .map_err(|error| map_turso_error("read label value counts", error))?
        {
            let key = row
                .get::<String>(0)
                .map_err(|error| map_turso_error("decode counted label key", error))?;
            let value = row
                .get::<String>(1)
                .map_err(|error| map_turso_error("decode counted label value", error))?;
            let count = row
                .get::<i64>(2)
                .map_err(|error| map_turso_error("decode label value count", error))?;
            counts.push(LabelValueCount {
                key,
                value,
                count: checked_label_count(count)?,
            });
        }
        Ok(counts)
    }

    async fn find_note_with_labels(
        &self,
        labels: &[(String, String)],
    ) -> StorageResult<Option<String>> {
        let _operation_guard = self.operation_guard().await;
        if labels.is_empty() {
            return Ok(None);
        }

        let predicates = (0..labels.len())
            .map(|index| {
                let key_param = index * 2 + 1;
                let value_param = key_param + 1;
                format!("(lk.key = ?{key_param} AND nl.value = ?{value_param})")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        let count_param = labels.len() * 2 + 1;
        let sql = format!(
            "SELECT nl.note_id
             FROM note_labels nl
             JOIN label_keys lk ON lk.id = nl.label_key_id
             JOIN notes n ON n.id = nl.note_id AND n.deleted_at IS NULL
             WHERE {predicates}
             GROUP BY nl.note_id
             HAVING COUNT(*) = ?{count_param}
             LIMIT 1"
        );
        let mut params = Vec::<turso::Value>::with_capacity(labels.len() * 2 + 1);
        for (key, value) in labels {
            params.push(key.clone().into());
            params.push(value.clone().into());
        }
        params.push((labels.len() as i64).into());

        let mut rows = self
            .connection
            .query(&sql, turso::params_from_iter(params))
            .await
            .map_err(|error| map_turso_error("query note by exact labels", error))?;
        rows.next()
            .await
            .map_err(|error| map_turso_error("read note by exact labels", error))?
            .map(|row| {
                row.get::<String>(0)
                    .map_err(|error| map_turso_error("decode note id by exact labels", error))
            })
            .transpose()
    }
}

fn checked_label_count(count: i64) -> StorageResult<usize> {
    usize::try_from(count).map_err(|_| {
        StorageError::new(
            StorageErrorKind::Operation,
            "label value count is outside the supported range",
        )
    })
}

async fn label_key_id_for_note_label_unlocked(
    session: &TursoSession,
    key: &str,
) -> StorageResult<i64> {
    let mut rows = session
        .connection
        .query(
            "SELECT id FROM label_keys WHERE key = ?1",
            turso::params![key],
        )
        .await
        .map_err(|error| map_turso_error("query label key for note label", error))?;
    let row = rows
        .next()
        .await
        .map_err(|error| map_turso_error("read label key for note label", error))?
        .ok_or_else(|| {
            StorageError::new(
                StorageErrorKind::Operation,
                format!("unknown label key: {key}"),
            )
        })?;
    row.get::<i64>(0)
        .map_err(|error| map_turso_error("decode label key id", error))
}

async fn insert_label_key_with_type_unlocked(
    session: &TursoSession,
    key: &str,
    description: &str,
    value_type: LabelValueType,
) -> StorageResult<()> {
    session
        .connection
        .execute(
            "INSERT INTO label_keys (key, description, value_type) VALUES (?1, ?2, ?3)",
            turso::params![key, description, value_type.as_str()],
        )
        .await
        .map_err(|error| map_turso_error("insert label key", error))?;
    Ok(())
}

pub(crate) async fn labels_for_note_unlocked(
    session: &TursoSession,
    note_id: &str,
) -> StorageResult<Vec<Label>> {
    let mut rows = session
        .connection
        .query(
            "SELECT lk.key, nl.value, lk.description, lk.value_type
             FROM note_labels nl JOIN label_keys lk ON lk.id = nl.label_key_id
             WHERE nl.note_id = ?1",
            turso::params![note_id],
        )
        .await
        .map_err(|error| map_turso_error("query note labels", error))?;
    let mut labels = Vec::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|error| map_turso_error("read note labels", error))?
    {
        labels.push(decode_note_label(&row)?);
    }
    Ok(labels)
}

pub(crate) async fn labels_for_notes_unlocked(
    session: &TursoSession,
    note_ids_json: &str,
) -> StorageResult<HashMap<String, Vec<Label>>> {
    let mut rows = session
        .connection
        .query(
            "SELECT lk.key, nl.value, lk.description, lk.value_type, nl.note_id
             FROM note_labels nl JOIN label_keys lk ON lk.id = nl.label_key_id
             WHERE nl.note_id IN (SELECT value FROM json_each(?1))
             ORDER BY nl.note_id, nl.label_key_id",
            turso::params![note_ids_json],
        )
        .await
        .map_err(|error| map_turso_error("query note labels", error))?;
    let mut labels = HashMap::<_, Vec<_>>::new();
    while let Some(row) = rows
        .next()
        .await
        .map_err(|error| map_turso_error("read note labels", error))?
    {
        let note_id = row
            .get::<String>(4)
            .map_err(|error| map_turso_error("decode labeled note ID", error))?;
        labels
            .entry(note_id)
            .or_default()
            .push(decode_note_label(&row)?);
    }
    Ok(labels)
}

fn decode_note_label(row: &turso::Row) -> StorageResult<Label> {
    let value_type = row
        .get::<String>(3)
        .map_err(|error| map_turso_error("decode note label value type", error))?;
    Ok(Label {
        key: row
            .get(0)
            .map_err(|error| map_turso_error("decode note label key", error))?,
        value: row
            .get(1)
            .map_err(|error| map_turso_error("decode note label value", error))?,
        description: row
            .get(2)
            .map_err(|error| map_turso_error("decode note label description", error))?,
        value_type: parse_value_type(&value_type)?,
    })
}

fn parse_value_type(value: &str) -> StorageResult<LabelValueType> {
    LabelValueType::from_str(value)
        .map_err(|error| StorageError::new(StorageErrorKind::Operation, error))
}
