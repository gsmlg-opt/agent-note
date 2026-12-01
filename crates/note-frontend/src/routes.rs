use yew::prelude::*;
use yew_router::prelude::*;

use crate::pages::{
    DashboardPage, LabelsPage, NewNotePage, NoteEditPage, NoteShowPage, NotesPage, OrgItemPage,
    OrgWorkspaceFilesPage, OrgWorkspaceNewPage, OrgWorkspacePage, OrgWorkspaceSettingsPage,
    OrgWorkspacesPage, SystemPage, TrashPage,
};

pub const DEFAULT_NOTES_PAGE_SIZE: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemSection {
    Appearance,
    Sync,
    Categories,
    Search,
    Duplicates,
    Storage,
    Backup,
}

impl SystemSection {
    pub const ALL: [Self; 7] = [
        Self::Appearance,
        Self::Sync,
        Self::Categories,
        Self::Search,
        Self::Duplicates,
        Self::Storage,
        Self::Backup,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Sync => "GaoNote sync",
            Self::Categories => "Category labels",
            Self::Search => "Note search",
            Self::Duplicates => "Duplicate note check",
            Self::Storage => "Storage",
            Self::Backup => "Backup",
        }
    }

    pub fn route(self) -> Route {
        match self {
            Self::Appearance => Route::SystemAppearance,
            Self::Sync => Route::SystemSync,
            Self::Categories => Route::SystemCategories,
            Self::Search => Route::SystemSearch,
            Self::Duplicates => Route::SystemDuplicates,
            Self::Storage => Route::SystemStorage,
            Self::Backup => Route::SystemBackup,
        }
    }

    pub fn saves_config(self) -> bool {
        matches!(
            self,
            Self::Sync | Self::Categories | Self::Search | Self::Duplicates
        )
    }
}

#[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct NotesQueryParams {
    pub current: usize,
    pub page_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub search: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recursive: Option<bool>,
}

impl Default for NotesQueryParams {
    fn default() -> Self {
        Self {
            current: 1,
            page_size: DEFAULT_NOTES_PAGE_SIZE,
            search: None,
            labels: None,
            scope: None,
            directory_id: None,
            recursive: None,
        }
    }
}

impl NotesQueryParams {
    pub fn validated(self) -> Option<Self> {
        (self.current >= 1 && matches!(self.page_size, 10 | 30 | 50 | 100 | 1000)).then_some(self)
    }
}

#[derive(Clone, Debug, Routable, PartialEq)]
pub enum Route {
    #[at("/")]
    Home,
    #[at("/notes")]
    Notes,
    #[at("/org")]
    Org,
    #[at("/org/new")]
    OrgWorkspaceNew,
    #[at("/org/:workspace_id/settings")]
    OrgWorkspaceSettings { workspace_id: String },
    #[at("/org/:workspace_id/files")]
    OrgWorkspaceFiles { workspace_id: String },
    #[at("/org/:workspace_id")]
    OrgWorkspace { workspace_id: String },
    #[at("/org/:workspace_id/items/:item_id")]
    OrgItem {
        workspace_id: String,
        item_id: String,
    },
    #[at("/notes/new")]
    NewNote,
    #[at("/notes/:id/show")]
    NoteShow { id: String },
    #[at("/notes/:id/edit")]
    NoteEdit { id: String },
    #[at("/labels")]
    Labels,
    #[at("/trash")]
    Trash,
    #[at("/system")]
    System,
    #[at("/system/appearance")]
    SystemAppearance,
    #[at("/system/sync")]
    SystemSync,
    #[at("/system/categories")]
    SystemCategories,
    #[at("/system/search")]
    SystemSearch,
    #[at("/system/duplicates")]
    SystemDuplicates,
    #[at("/system/storage")]
    SystemStorage,
    #[at("/system/backup")]
    SystemBackup,
    #[not_found]
    #[at("/404")]
    NotFound,
}

impl Route {
    pub fn system_section(&self) -> Option<SystemSection> {
        match self {
            Self::System | Self::SystemAppearance => Some(SystemSection::Appearance),
            Self::SystemSync => Some(SystemSection::Sync),
            Self::SystemCategories => Some(SystemSection::Categories),
            Self::SystemSearch => Some(SystemSection::Search),
            Self::SystemDuplicates => Some(SystemSection::Duplicates),
            Self::SystemStorage => Some(SystemSection::Storage),
            Self::SystemBackup => Some(SystemSection::Backup),
            _ => None,
        }
    }

    pub fn document_title(&self) -> String {
        match self {
            Self::Home => "Home | agent-note".to_owned(),
            Self::Notes => "Notes | agent-note".to_owned(),
            Self::Org => "Org | agent-note".to_owned(),
            Self::OrgWorkspaceNew => "Create Org workspace | agent-note".to_owned(),
            Self::OrgWorkspaceSettings { workspace_id } => {
                format!("Edit Org workspace {workspace_id} | agent-note")
            }
            Self::OrgWorkspaceFiles { workspace_id } => {
                format!("Org files {workspace_id} | agent-note")
            }
            Self::OrgWorkspace { workspace_id } => {
                format!("Org workspace {workspace_id} | agent-note")
            }
            Self::OrgItem { item_id, .. } => format!("Org item {item_id} | agent-note"),
            Self::NewNote => "New note | agent-note".to_owned(),
            Self::NoteShow { id } => format!("Note {id} | agent-note"),
            Self::NoteEdit { id } => format!("Edit note {id} | agent-note"),
            Self::Labels => "Labels | agent-note".to_owned(),
            Self::Trash => "Trash | agent-note".to_owned(),
            Self::System => "System | agent-note".to_owned(),
            Self::SystemAppearance => "Appearance | System | agent-note".to_owned(),
            Self::SystemSync => "GaoNote sync | System | agent-note".to_owned(),
            Self::SystemCategories => "Category labels | System | agent-note".to_owned(),
            Self::SystemSearch => "Note search | System | agent-note".to_owned(),
            Self::SystemDuplicates => "Duplicate note check | System | agent-note".to_owned(),
            Self::SystemStorage => "Storage | System | agent-note".to_owned(),
            Self::SystemBackup => "Backup | System | agent-note".to_owned(),
            Self::NotFound => "Page not found | agent-note".to_owned(),
        }
    }
}

#[derive(Properties, PartialEq)]
struct SystemRouteProps {
    section: SystemSection,
    #[prop_or_default]
    legacy: bool,
}

#[function_component(SystemRoute)]
fn system_route(props: &SystemRouteProps) -> Html {
    let navigator = use_navigator();
    use_effect_with((props.legacy, navigator), |(legacy, navigator)| {
        if *legacy {
            if let Some(navigator) = navigator {
                navigator.replace(&Route::SystemAppearance);
            }
        }
        || ()
    });

    html! { <SystemPage section={props.section} /> }
}

pub fn switch(route: Route) -> Html {
    match route {
        Route::Home => html! { <DashboardPage /> },
        Route::Notes => html! { <NotesPage /> },
        Route::Org => html! { <OrgWorkspacesPage /> },
        Route::OrgWorkspaceNew => html! { <OrgWorkspaceNewPage /> },
        Route::OrgWorkspaceSettings { workspace_id } => {
            html! { <OrgWorkspaceSettingsPage {workspace_id} /> }
        }
        Route::OrgWorkspaceFiles { workspace_id } => {
            html! { <OrgWorkspaceFilesPage {workspace_id} /> }
        }
        Route::OrgWorkspace { workspace_id } => {
            html! { <OrgWorkspacePage {workspace_id} /> }
        }
        Route::OrgItem {
            workspace_id,
            item_id,
        } => html! { <OrgItemPage {workspace_id} {item_id} /> },
        Route::NewNote => html! { <NewNotePage /> },
        Route::NoteShow { id } => html! { <NoteShowPage {id} /> },
        Route::NoteEdit { id } => html! { <NoteEditPage {id} /> },
        Route::Labels => html! { <LabelsPage /> },
        Route::Trash => html! { <TrashPage /> },
        Route::System => {
            html! { <SystemRoute section={SystemSection::Appearance} legacy={true} /> }
        }
        Route::SystemAppearance => html! { <SystemRoute section={SystemSection::Appearance} /> },
        Route::SystemSync => html! { <SystemRoute section={SystemSection::Sync} /> },
        Route::SystemCategories => html! { <SystemRoute section={SystemSection::Categories} /> },
        Route::SystemSearch => html! { <SystemRoute section={SystemSection::Search} /> },
        Route::SystemDuplicates => html! { <SystemRoute section={SystemSection::Duplicates} /> },
        Route::SystemStorage => html! { <SystemRoute section={SystemSection::Storage} /> },
        Route::SystemBackup => html! { <SystemRoute section={SystemSection::Backup} /> },
        Route::NotFound => html! { <p class="empty">{ "Page not found." }</p> },
    }
}

#[cfg(test)]
mod tests {
    use super::{NotesQueryParams, Route, DEFAULT_NOTES_PAGE_SIZE};
    use yew_router::Routable;

    #[test]
    fn system_modules_have_distinct_bookmarkable_routes_and_titles() {
        for (path, label) in [
            ("/system/appearance", "Appearance"),
            ("/system/sync", "GaoNote sync"),
            ("/system/categories", "Category labels"),
            ("/system/search", "Note search"),
            ("/system/duplicates", "Duplicate note check"),
            ("/system/storage", "Storage"),
            ("/system/backup", "Backup"),
        ] {
            let route = Route::recognize(path).expect("system module route must be recognized");
            assert_eq!(route.to_path(), path);
            assert_eq!(
                route.document_title(),
                format!("{label} | System | agent-note")
            );
        }
    }

    #[test]
    fn recognizes_org_directory_as_a_first_class_route() {
        assert_eq!(Route::recognize("/org"), Some(Route::Org));
        assert_eq!(Route::Org.to_path(), "/org");
    }

    #[test]
    fn recognizes_workspace_and_item_context_routes() {
        assert_eq!(
            Route::recognize("/org/workspace-a"),
            Some(Route::OrgWorkspace {
                workspace_id: "workspace-a".into()
            })
        );
        assert_eq!(
            Route::recognize("/org/workspace-a/items/item-1"),
            Some(Route::OrgItem {
                workspace_id: "workspace-a".into(),
                item_id: "item-1".into(),
            })
        );
    }

    #[test]
    fn recognizes_org_workspace_management_routes() {
        assert_eq!(Route::recognize("/org/new"), Some(Route::OrgWorkspaceNew));
        assert_eq!(Route::OrgWorkspaceNew.to_path(), "/org/new");
        assert_eq!(
            Route::recognize("/org/workspace-a/settings"),
            Some(Route::OrgWorkspaceSettings {
                workspace_id: "workspace-a".into(),
            })
        );
        assert_eq!(
            Route::OrgWorkspaceSettings {
                workspace_id: "workspace-a".into(),
            }
            .to_path(),
            "/org/workspace-a/settings"
        );
    }

    #[test]
    fn recognizes_org_workspace_files_before_the_terminal_workspace_route() {
        assert_eq!(
            Route::recognize("/org/workspace-a/files"),
            Some(Route::OrgWorkspaceFiles {
                workspace_id: "workspace-a".into(),
            })
        );
        assert_eq!(
            Route::OrgWorkspaceFiles {
                workspace_id: "workspace-a".into(),
            }
            .to_path(),
            "/org/workspace-a/files"
        );
        assert_eq!(
            Route::OrgWorkspaceFiles {
                workspace_id: "workspace-a".into(),
            }
            .document_title(),
            "Org files workspace-a | agent-note"
        );

        let switch_source = include_str!("routes.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        assert!(switch_source.contains("<OrgWorkspaceFilesPage {workspace_id} />"));
        assert!(
            switch_source.find("/org/:workspace_id/files")
                < switch_source.find("/org/:workspace_id\")")
        );
    }

    #[test]
    fn maps_org_routes_to_specific_document_titles() {
        assert_eq!(Route::Org.document_title(), "Org | agent-note");
        assert_eq!(
            Route::OrgWorkspace {
                workspace_id: "release-ops".into(),
            }
            .document_title(),
            "Org workspace release-ops | agent-note"
        );
        assert_eq!(
            Route::OrgItem {
                workspace_id: "release-ops".into(),
                item_id: "ship-console".into(),
            }
            .document_title(),
            "Org item ship-console | agent-note"
        );
        assert_eq!(Route::Notes.document_title(), "Notes | agent-note");
    }

    #[test]
    fn rejects_semantically_invalid_notes_return_context() {
        let query = NotesQueryParams {
            current: 0,
            page_size: 17,
            search: None,
            ..NotesQueryParams::default()
        };

        assert_eq!(query.validated(), None);
    }

    #[test]
    fn accepts_normalized_notes_return_context() {
        let query = NotesQueryParams {
            current: 3,
            page_size: 30,
            search: Some("release notes".to_string()),
            labels: Some("status=draft".to_string()),
            ..NotesQueryParams::default()
        };

        assert_eq!(query.clone().validated(), Some(query));
    }

    #[test]
    fn recognizes_new_note_route_and_distinguishes_it_from_other_notes_routes() {
        assert_eq!(Route::recognize("/notes/new"), Some(Route::NewNote));
        assert_eq!(Route::NewNote.to_path(), "/notes/new");
        assert_eq!(Route::NewNote.document_title(), "New note | agent-note");

        assert_eq!(Route::recognize("/notes"), Some(Route::Notes));
        assert_eq!(
            Route::recognize("/notes/note-123/show"),
            Some(Route::NoteShow {
                id: "note-123".into()
            })
        );
        assert_eq!(
            Route::recognize("/notes/note-123/edit"),
            Some(Route::NoteEdit {
                id: "note-123".into()
            })
        );
        assert_ne!(Route::recognize("/new"), Some(Route::NewNote));
    }

    #[test]
    fn default_notes_page_size_is_a_supported_existing_page_size() {
        assert!(matches!(DEFAULT_NOTES_PAGE_SIZE, 10 | 30 | 50 | 100 | 1000));
        assert_eq!(DEFAULT_NOTES_PAGE_SIZE, 10);
    }
}
