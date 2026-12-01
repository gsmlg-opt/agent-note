use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use unicode_normalization::UnicodeNormalization;

pub const ROOT_DIRECTORY_ID: &str = "00000000-0000-0000-0000-000000000000";
pub const MAX_DIRECTORY_DEPTH: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Directory {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub description: String,
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirectoryBreadcrumb {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NoteLocation {
    pub directory_id: String,
    pub placement_revision: i64,
    pub placement_updated_at: Option<i64>,
}

impl Default for NoteLocation {
    fn default() -> Self {
        Self {
            directory_id: ROOT_DIRECTORY_ID.to_owned(),
            placement_revision: 0,
            placement_updated_at: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DirectoryScope {
    #[default]
    All,
    Unfiled,
    Directory {
        id: String,
        recursive: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct InvalidDirectoryName;

pub fn normalize_directory_name(input: &str) -> Result<String, InvalidDirectoryName> {
    // Reject controls before trimming, so a path component cannot hide them at either end.
    if input.chars().any(char::is_control) {
        return Err(InvalidDirectoryName);
    }
    let name: String = input.trim().nfc().collect();
    if matches!(name.as_str(), "" | "." | "..")
        || name.contains(['/', '\\'])
        || name.chars().count() > 128
    {
        return Err(InvalidDirectoryName);
    }
    Ok(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectoryTreeError {
    InvalidRoot,
    DuplicateId,
    MissingParent,
    NameConflict,
    Cycle,
    Depth,
}

#[derive(Debug)]
pub struct DirectoryTree {
    directories: HashMap<String, Directory>,
    children: HashMap<String, Vec<String>>,
    depth: HashMap<String, usize>,
}

impl DirectoryTree {
    pub fn new(directories: Vec<Directory>) -> Result<Self, DirectoryTreeError> {
        let mut by_id = HashMap::with_capacity(directories.len());
        for directory in directories {
            if by_id.insert(directory.id.clone(), directory).is_some() {
                return Err(DirectoryTreeError::DuplicateId);
            }
        }
        if !by_id
            .get(ROOT_DIRECTORY_ID)
            .is_some_and(|root| root.parent_id.is_none())
        {
            return Err(DirectoryTreeError::InvalidRoot);
        }

        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        for directory in by_id.values().filter(|entry| entry.id != ROOT_DIRECTORY_ID) {
            let parent_id = directory
                .parent_id
                .as_ref()
                .filter(|id| by_id.contains_key(id.as_str()))
                .ok_or(DirectoryTreeError::MissingParent)?;
            children
                .entry(parent_id.clone())
                .or_default()
                .push(directory.id.clone());
        }
        for siblings in children.values_mut() {
            siblings.sort_unstable_by(|a, b| by_id[a].name.cmp(&by_id[b].name).then(a.cmp(b)));
            if siblings
                .windows(2)
                .any(|ids| by_id[&ids[0]].name == by_id[&ids[1]].name)
            {
                return Err(DirectoryTreeError::NameConflict);
            }
        }

        let mut tree = Self {
            directories: by_id,
            children,
            depth: HashMap::new(),
        };
        let mut queue = VecDeque::from([(ROOT_DIRECTORY_ID.to_owned(), 0)]);
        while let Some((id, depth)) = queue.pop_front() {
            if depth > MAX_DIRECTORY_DEPTH {
                return Err(DirectoryTreeError::Depth);
            }
            queue.extend(
                tree.child_ids(&id)
                    .iter()
                    .cloned()
                    .map(|id| (id, depth + 1)),
            );
            tree.depth.insert(id, depth);
        }
        // With exactly one parent for each non-root node, disconnected nodes imply a cycle.
        if tree.depth.len() != tree.directories.len() {
            return Err(DirectoryTreeError::Cycle);
        }
        Ok(tree)
    }

    pub fn get(&self, id: &str) -> Option<&Directory> {
        self.directories.get(id)
    }

    pub fn child_ids(&self, id: &str) -> &[String] {
        self.children.get(id).map_or(&[], Vec::as_slice)
    }

    pub fn subtree_ids(&self, id: &str) -> Vec<String> {
        let mut queue = VecDeque::from([id]);
        let mut ids = Vec::new();
        while let Some(current) = queue.pop_front() {
            ids.push(current.to_owned());
            queue.extend(self.child_ids(current).iter().map(String::as_str));
        }
        ids
    }

    pub fn breadcrumbs(&self, id: &str) -> Vec<DirectoryBreadcrumb> {
        let mut path = Vec::new();
        let mut current = self.get(id);
        while let Some(directory) = current {
            path.push(DirectoryBreadcrumb {
                id: directory.id.clone(),
                name: directory.name.clone(),
            });
            current = directory
                .parent_id
                .as_deref()
                .and_then(|parent| self.get(parent));
        }
        path.reverse();
        path
    }

    pub fn validate_position(
        &self,
        id: Option<&str>,
        parent_id: &str,
        name: &str,
    ) -> Result<(), DirectoryTreeError> {
        let parent_depth = self
            .depth
            .get(parent_id)
            .ok_or(DirectoryTreeError::MissingParent)?;
        let mut height = 1;
        if let Some(id) = id {
            let source_depth = self
                .depth
                .get(id)
                .ok_or(DirectoryTreeError::MissingParent)?;
            for child in self.subtree_ids(id) {
                if child == parent_id {
                    return Err(DirectoryTreeError::Cycle);
                }
                height = height.max(self.depth[&child] - source_depth + 1);
            }
        }
        if parent_depth + height > MAX_DIRECTORY_DEPTH {
            return Err(DirectoryTreeError::Depth);
        }
        if self
            .child_ids(parent_id)
            .iter()
            .any(|child| Some(child.as_str()) != id && self.directories[child].name == name)
        {
            return Err(DirectoryTreeError::NameConflict);
        }
        Ok(())
    }
}
