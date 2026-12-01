use crate::{load_directory_tree, validate_directory_id, validated_directory_name, ExportNote};
use note_core::{Directory, DirectoryTree, NoteLocation, ROOT_DIRECTORY_ID};
use note_storage::StorageSession;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Serialize, Deserialize)]
pub struct ExportDirectory {
    pub id: String,
    pub parent_id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Serialize, Deserialize)]
pub struct ExportPlacement {
    pub note_id: String,
    pub directory_id: String,
    pub updated_at: i64,
}

pub(crate) async fn export_directories(
    session: &dyn StorageSession,
) -> anyhow::Result<Vec<ExportDirectory>> {
    let tree = load_directory_tree(session).await?;
    tree.subtree_ids(ROOT_DIRECTORY_ID)
        .into_iter()
        .skip(1)
        .map(|id| {
            let entry = tree.get(&id).expect("validated directory");
            Ok(ExportDirectory {
                id,
                parent_id: entry.parent_id.clone().expect("validated parent"),
                name: entry.name.clone(),
                description: entry.description.clone(),
                created_at: entry.created_at,
                updated_at: entry.updated_at,
            })
        })
        .collect()
}

pub(crate) async fn export_placements(
    session: &dyn StorageSession,
    note_ids: &[String],
) -> anyhow::Result<Vec<ExportPlacement>> {
    let mut placements = session
        .note_locations(note_ids)
        .await?
        .into_iter()
        .map(|(note_id, location)| {
            let updated_at = location.placement_updated_at.ok_or_else(|| {
                anyhow::anyhow!("explicit placement for note {note_id} has no timestamp")
            })?;
            Ok(ExportPlacement {
                note_id,
                directory_id: location.directory_id,
                updated_at,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    placements.sort_unstable_by(|a, b| a.note_id.cmp(&b.note_id));
    Ok(placements)
}

#[derive(Default)]
pub(crate) struct DirectoryImport {
    directories: Vec<Directory>,
    pub placements: HashMap<String, NoteLocation>,
}

impl DirectoryImport {
    pub fn validate(
        directories: Vec<ExportDirectory>,
        placements: Vec<ExportPlacement>,
        notes: &[ExportNote],
    ) -> anyhow::Result<Self> {
        let root = Directory {
            id: ROOT_DIRECTORY_ID.to_owned(),
            parent_id: None,
            name: "Unfiled".to_owned(),
            description: String::new(),
            revision: 1,
            created_at: 0,
            updated_at: 0,
        };
        let mut entries = vec![root];
        for entry in directories {
            entries.push(Directory {
                id: validate_directory_id(&entry.id)?,
                parent_id: Some(validate_directory_id(&entry.parent_id)?),
                name: validated_directory_name(&entry.name)?,
                description: entry.description,
                revision: 1,
                created_at: entry.created_at,
                updated_at: entry.updated_at,
            });
        }
        let tree = DirectoryTree::new(entries)
            .map_err(|error| anyhow::anyhow!("invalid backup directory tree: {error:?}"))?;
        let mut note_ids = HashSet::new();
        for note in notes {
            anyhow::ensure!(
                note_ids.insert(note.id.as_str()),
                "duplicate backup note ID {}",
                note.id
            );
        }
        let mut locations = HashMap::new();
        for placement in placements {
            let directory_id = validate_directory_id(&placement.directory_id)?;
            anyhow::ensure!(
                tree.get(&directory_id).is_some(),
                "backup placement references missing directory {directory_id}"
            );
            anyhow::ensure!(
                note_ids.contains(placement.note_id.as_str()),
                "backup placement references missing note {}",
                placement.note_id
            );
            anyhow::ensure!(
                locations
                    .insert(
                        placement.note_id.clone(),
                        NoteLocation {
                            directory_id,
                            placement_revision: 1,
                            placement_updated_at: Some(placement.updated_at),
                        }
                    )
                    .is_none(),
                "duplicate backup placement for note {}",
                placement.note_id
            );
        }
        let directories = tree
            .subtree_ids(ROOT_DIRECTORY_ID)
            .into_iter()
            .skip(1)
            .map(|id| tree.get(&id).expect("validated directory").clone())
            .collect();
        Ok(Self {
            directories,
            placements: locations,
        })
    }

    /// Recheck conflicts using current data while holding the import write transaction.
    pub async fn persist(
        &self,
        transaction: &dyn StorageSession,
    ) -> anyhow::Result<(usize, usize)> {
        if self.directories.is_empty() {
            return Ok((0, 0));
        }
        let current = transaction.all_directories().await?;
        let by_id: HashMap<_, _> = current
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        let mut new = Vec::new();
        let mut reused = 0;
        for directory in &self.directories {
            if let Some(local) = by_id.get(directory.id.as_str()) {
                anyhow::ensure!(
                    local.parent_id == directory.parent_id
                        && local.name == directory.name
                        && local.description == directory.description,
                    "backup directory {} conflicts with the local directory of the same ID",
                    directory.id
                );
                reused += 1;
            } else {
                new.push(directory);
            }
        }

        let mut merged = current;
        merged.extend(new.iter().map(|directory| (*directory).clone()));
        DirectoryTree::new(merged).map_err(|error| {
            anyhow::anyhow!("backup directory tree conflicts with local data: {error:?}")
        })?;
        for directory in &new {
            transaction.insert_directory(directory).await?;
        }
        Ok((new.len(), reused))
    }
}
