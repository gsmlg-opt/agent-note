use std::{cell::Cell, rc::Rc};

use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlInputElement, HtmlTextAreaElement};
use yew::prelude::*;
use yew_duskmoon::{Alert, DmMarkdown};
use yew_router::prelude::*;

use crate::api::{self, Directory, DirectoryCrumb, DirectoryError, MoveNoteEntry, NoteScope};
use crate::components::{icons, Modal};
use crate::routes::{NotesQueryParams, Route};

pub fn scope_label(scope: &NoteScope) -> &'static str {
    match scope {
        NoteScope::All => "All notes",
        NoteScope::Unfiled => "Unfiled",
        NoteScope::Directory { .. } => "This directory",
    }
}

fn direct_scope(id: String) -> NoteScope {
    NoteScope::Directory {
        id,
        recursive: false,
    }
}

fn scope_link(
    label: &str,
    target: NoteScope,
    current: &NoteScope,
    navigate: &Callback<NoteScope>,
) -> Html {
    let active = match (&target, current) {
        (NoteScope::Directory { id: target, .. }, NoteScope::Directory { id: current, .. }) => {
            target == current
        }
        _ => &target == current,
    };
    let onclick = {
        let navigate = navigate.clone();
        Callback::from(move |_| navigate.emit(target.clone()))
    };
    html! {
        <button type="button" class="directory-link" aria-current={active.then_some("location")} {onclick}>
            { label }
        </button>
    }
}

#[derive(Properties, PartialEq)]
pub struct DirectorySidebarProps {
    pub scope: NoteScope,
    pub navigate: Callback<NoteScope>,
    pub refresh: usize,
    pub on_create: Callback<MouseEvent>,
}

#[function_component(DirectorySidebar)]
pub fn directory_sidebar(props: &DirectorySidebarProps) -> Html {
    html! {
        <nav class="directory-sidebar" aria-label="Note directories">
            <header>
                <h2>{ "Directories" }</h2>
                <button type="button" class="btn btn-ghost btn-sm btn-square" aria-label="New top-level directory"
                    title="New top-level directory" onclick={props.on_create.clone()}>
                    { icons::plus() }
                </button>
            </header>
            <div class="directory-fixed-views">
                { scope_link("All notes", NoteScope::All, &props.scope, &props.navigate) }
                { scope_link("Unfiled", NoteScope::Unfiled, &props.scope, &props.navigate) }
            </div>
            <DirectoryBranch scope={props.scope.clone()} navigate={props.navigate.clone()} refresh={props.refresh} />
        </nav>
    }
}

#[derive(Properties, PartialEq)]
struct DirectoryBranchProps {
    #[prop_or_default]
    parent_id: Option<String>,
    scope: NoteScope,
    navigate: Callback<NoteScope>,
    refresh: usize,
}

#[function_component(DirectoryBranch)]
fn directory_branch(props: &DirectoryBranchProps) -> Html {
    let offset = use_state(|| 0usize);
    let response = use_state(|| None::<Result<api::DirectoryPage, DirectoryError>>);
    {
        let response = response.clone();
        let offset = offset.clone();
        use_effect_with(
            (props.parent_id.clone(), props.refresh, *offset),
            move |(id, _, start)| {
                let active = Rc::new(Cell::new(true));
                let request_active = active.clone();
                let id = id.clone();
                let start = *start;
                spawn_local(async move {
                    let result = api::list_directories(id.as_deref(), start).await;
                    if request_active.get() {
                        if let Ok(page) = &result {
                            let last = last_directory_page_offset(page.total);
                            if start > last {
                                offset.set(last);
                                return;
                            }
                        }
                        response.set(Some(result));
                    }
                });
                move || active.set(false)
            },
        );
    }

    match &*response {
        None => html! { <p class="directory-loading" role="status">{ "Loading directories…" }</p> },
        Some(Err(error)) => {
            html! { <p class="directory-loading" role="alert">{ error.to_string() }</p> }
        }
        Some(Ok(page)) => html! {
            <>
                if !page.directories.is_empty() {
                    <ul class="directory-tree">
                        { for page.directories.iter().map(|directory| html! {
                            <DirectoryBranchItem key={directory.id.clone()} directory={directory.clone()}
                                scope={props.scope.clone()} navigate={props.navigate.clone()} refresh={props.refresh} />
                        }) }
                    </ul>
                } else if props.parent_id.is_some() {
                    <p class="directory-loading">{ "No subdirectories" }</p>
                }
                { directory_pager(page.total, *offset, Callback::from(move |next| offset.set(next)), "Directory tree pages") }
            </>
        },
    }
}

#[derive(Properties, PartialEq)]
struct DirectoryBranchItemProps {
    directory: Directory,
    scope: NoteScope,
    navigate: Callback<NoteScope>,
    refresh: usize,
}

#[function_component(DirectoryBranchItem)]
fn directory_branch_item(props: &DirectoryBranchItemProps) -> Html {
    let expanded = use_state(|| false);
    let onclick = {
        let expanded = expanded.clone();
        Callback::from(move |_| expanded.set(!*expanded))
    };
    html! {
        <li>
            <div class="directory-tree-row">
                <button type="button" class="btn btn-ghost btn-sm btn-square directory-expand"
                    aria-expanded={expanded.to_string()}
                    aria-label={format!("{} {}", if *expanded { "Collapse" } else { "Expand" }, props.directory.name)}
                    {onclick}>
                    <span aria-hidden="true">{ if *expanded { "▾" } else { "▸" } }</span>
                </button>
                { scope_link(&props.directory.name, direct_scope(props.directory.id.clone()), &props.scope, &props.navigate) }
            </div>
            if *expanded {
                <DirectoryBranch parent_id={props.directory.id.clone()} scope={props.scope.clone()}
                    navigate={props.navigate.clone()} refresh={props.refresh} />
            }
        </li>
    }
}

pub fn last_directory_page_offset(total: usize) -> usize {
    total.saturating_sub(1) / api::DIRECTORY_PAGE_SIZE * api::DIRECTORY_PAGE_SIZE
}

fn directory_pager(
    total: usize,
    start: usize,
    on_page: Callback<usize>,
    label: &'static str,
) -> Html {
    let page_size = api::DIRECTORY_PAGE_SIZE;
    if total <= page_size {
        return html! {};
    }
    let on_previous = on_page
        .clone()
        .reform(move |_: MouseEvent| start.saturating_sub(page_size));
    let on_next = on_page.reform(move |_: MouseEvent| start.saturating_add(page_size));
    html! {
        <nav class="directory-pager" aria-label={label}>
            <button type="button" class="btn btn-ghost btn-sm" disabled={start == 0} onclick={on_previous}>{ "Previous" }</button>
            <span>{ format!("{}–{} of {total}", start + 1, start.saturating_add(page_size).min(total)) }</span>
            <button type="button" class="btn btn-ghost btn-sm" disabled={start.saturating_add(page_size) >= total} onclick={on_next}>{ "Next" }</button>
        </nav>
    }
}

#[derive(Clone, PartialEq)]
pub enum DirectoryAction {
    Create {
        parent_id: Option<String>,
    },
    Edit(Directory),
    Move(Directory),
    Delete {
        directory: Directory,
        counts: DirectoryCounts,
    },
}

#[derive(Clone, PartialEq)]
pub struct DirectoryCounts {
    children: usize,
    active: usize,
    trash: usize,
}

impl DirectoryCounts {
    fn is_empty(&self) -> bool {
        self.children == 0 && self.active == 0 && self.trash == 0
    }

    fn describe(&self) -> String {
        let directory = if self.children == 1 {
            "subdirectory"
        } else {
            "subdirectories"
        };
        let active_note = if self.active == 1 { "note" } else { "notes" };
        let trashed_note = if self.trash == 1 { "note" } else { "notes" };
        format!(
            "{} {directory} · {} active {active_note} · {} {trashed_note} in Trash",
            self.children, self.active, self.trash
        )
    }
}

#[derive(Properties, PartialEq)]
pub struct DirectoryIndexProps {
    pub overview: Rc<api::DirectoryOverview>,
    pub directory_offset: usize,
    pub on_page: Callback<usize>,
    pub scope: NoteScope,
    pub navigate: Callback<NoteScope>,
    pub on_action: Callback<DirectoryAction>,
}

#[function_component(DirectoryIndex)]
pub fn directory_index(props: &DirectoryIndexProps) -> Html {
    let overview = &props.overview;
    let directory = &overview.directory;
    let root = directory.id == overview.root_directory_id;
    let counts = DirectoryCounts {
        children: overview.directory_total,
        active: overview.active_note_count,
        trash: overview.trashed_note_count,
    };
    let on_action = |action: DirectoryAction| {
        let callback = props.on_action.clone();
        Callback::from(move |_| callback.emit(action.clone()))
    };
    let navigate_all = {
        let navigate = props.navigate.clone();
        Callback::from(move |_| navigate.emit(NoteScope::All))
    };
    let is_current = |crumb: &DirectoryCrumb| crumb.id == directory.id;
    html! {
        <section class="directory-index" aria-label="Directory overview">
            <nav class="directory-breadcrumbs" aria-label="Directory path">
                <ol>
                    <li><button type="button" onclick={navigate_all}>{ "All notes" }</button></li>
                    { for overview.breadcrumbs.iter().filter(|crumb| crumb.id != overview.root_directory_id && !is_current(crumb)).map(|crumb| {
                        let navigate = props.navigate.clone();
                        let target = direct_scope(crumb.id.clone());
                        let onclick = Callback::from(move |_| navigate.emit(target.clone()));
                        html! { <li key={crumb.id.clone()}><button type="button" {onclick}>{ crumb.name.clone() }</button></li> }
                    }) }
                    <li aria-current="location">{ if root { "Unfiled" } else { &directory.name } }</li>
                </ol>
            </nav>
            <div class="directory-index-heading">
                <div>
                    <h2>{ if root { "Unfiled" } else { &directory.name } }</h2>
                    <p class="directory-counts">
                        <span>{ counts.describe() }</span>
                        if counts.trash != 0 {
                            <Link<Route, NotesQueryParams> to={Route::Trash} query={Some(NotesQueryParams {
                                scope: Some("directory".into()), directory_id: Some(directory.id.clone()),
                                ..NotesQueryParams::default()
                            })}>{ "View in Trash" }</Link<Route, NotesQueryParams>>
                        }
                    </p>
                </div>
                <div class="directory-index-actions">
                    <button type="button" class="btn btn-outline btn-sm"
                        onclick={on_action(DirectoryAction::Create { parent_id: Some(directory.id.clone()) })}>
                        { icons::plus() } { "New subdirectory" }
                    </button>
                    if !root {
                        <details class="directory-action-menu">
                            <summary class="btn btn-outline btn-sm">{ "Manage directory" }</summary>
                            <div>
                                <button type="button" class="btn btn-ghost btn-sm" onclick={on_action(DirectoryAction::Edit(directory.clone()))}>
                                    { "Rename or edit description" }
                                </button>
                                <button type="button" class="btn btn-ghost btn-sm" onclick={on_action(DirectoryAction::Move(directory.clone()))}>
                                    { "Move directory" }
                                </button>
                                <button type="button" class="btn btn-ghost btn-sm"
                                    onclick={on_action(DirectoryAction::Delete { directory: directory.clone(), counts })}>
                                    { "Delete directory" }
                                </button>
                            </div>
                        </details>
                    }
                </div>
            </div>
            if !directory.description.is_empty() {
                <div class="directory-description">
                    <DmMarkdown markdown={AttrValue::from(directory.description.clone())} />
                </div>
            }
            if !overview.directories.is_empty() {
                <ul class="directory-children" aria-label="Subdirectories">
                    { for overview.directories.iter().map(|child| html! {
                        <li key={child.id.clone()}>
                            { scope_link(&child.name, direct_scope(child.id.clone()), &props.scope, &props.navigate) }
                        </li>
                    }) }
                </ul>
                { directory_pager(overview.directory_total, props.directory_offset, props.on_page.clone(), "Subdirectory pages") }
            }
        </section>
    }
}

#[derive(Properties, PartialEq)]
struct DirectoryPickerProps {
    disabled: bool,
    #[prop_or_default]
    excluded: Option<String>,
    #[prop_or_default]
    current: Option<String>,
    on_target: Callback<Option<String>>,
}

#[function_component(DirectoryPicker)]
fn directory_picker(props: &DirectoryPickerProps) -> Html {
    let path = use_state(Vec::<DirectoryCrumb>::new);
    let offset = use_state(|| 0usize);
    let response = use_state(|| None::<Result<api::DirectoryPage, DirectoryError>>);
    {
        let response = response.clone();
        let on_target = props.on_target.clone();
        let current = props.current.clone();
        use_effect_with(
            (path.last().map(|crumb| crumb.id.clone()), *offset),
            move |(parent, start)| {
                let active = Rc::new(Cell::new(true));
                let request_active = active.clone();
                let parent = parent.clone();
                let start = *start;
                response.set(None);
                on_target.emit(None);
                spawn_local(async move {
                    let result = api::list_directories(parent.as_deref(), start).await;
                    if request_active.get() {
                        if let Ok(page) = &result {
                            let id = parent.unwrap_or_else(|| page.root_directory_id.clone());
                            on_target.emit((current.as_deref() != Some(&id)).then_some(id));
                        }
                        response.set(Some(result));
                    }
                });
                move || active.set(false)
            },
        );
    }

    let go_to = |next: Vec<DirectoryCrumb>| {
        let path = path.clone();
        let offset = offset.clone();
        let on_target = props.on_target.clone();
        Callback::from(move |_| {
            on_target.emit(None);
            path.set(next.clone());
            offset.set(0);
        })
    };
    html! {
        <div class="directory-picker">
            <p>{ "Choose the destination directory." }</p>
            <nav class="directory-breadcrumbs" aria-label="Destination path">
                <ol>
                    <li>
                        <button type="button" disabled={props.disabled || path.is_empty()} onclick={go_to(Vec::new())}>
                            { "Unfiled (root)" }
                        </button>
                    </li>
                    { for path.iter().enumerate().map(|(index, crumb)| html! {
                        <li key={crumb.id.clone()}>
                            <button type="button" disabled={props.disabled || index + 1 == path.len()}
                                onclick={go_to(path[..=index].to_vec())}>
                                { crumb.name.clone() }
                            </button>
                        </li>
                    }) }
                </ol>
            </nav>
            { match &*response {
                None => html! { <p class="directory-loading" role="status">{ "Loading destinations…" }</p> },
                Some(Err(error)) => html! {
                    <Alert variant={Some("error".to_string())}><span>{ error.to_string() }</span></Alert>
                },
                Some(Ok(page)) => {
                    let children = page.directories.iter()
                        .filter(|child| props.excluded.as_deref() != Some(&child.id))
                        .collect::<Vec<_>>();
                    html! {
                        <>
                            if children.is_empty() {
                                <p class="directory-loading">{ "No subdirectories on this page." }</p>
                            } else {
                                <ul class="directory-children" aria-label="Destination subdirectories">
                                    { for children.into_iter().map(|child| {
                                        let mut next = (*path).clone();
                                        next.push(DirectoryCrumb { id: child.id.clone(), name: child.name.clone() });
                                        html! {
                                            <li key={child.id.clone()}>
                                                <button type="button" class="directory-link" disabled={props.disabled} onclick={go_to(next)}>
                                                    { child.name.clone() }
                                                </button>
                                            </li>
                                        }
                                    }) }
                                </ul>
                            }
                            if !props.disabled {
                                { directory_pager(page.total, *offset, Callback::from(move |next| offset.set(next)), "Destination pages") }
                            }
                        </>
                    }
                }
            } }
        </div>
    }
}

#[derive(Properties, PartialEq)]
pub struct MoveNotesDialogProps {
    pub entries: Vec<MoveNoteEntry>,
    #[prop_or_default]
    pub current: Option<String>,
    pub on_close: Callback<()>,
    pub on_finished: Callback<Result<(), DirectoryError>>,
}

#[function_component(MoveNotesDialog)]
pub fn move_notes_dialog(props: &MoveNotesDialogProps) -> Html {
    let target = use_state_eq(|| None::<String>);
    let error = use_state(|| None::<DirectoryError>);
    let pending = use_state(|| false);
    let in_flight = use_mut_ref(|| false);
    let on_target = {
        let target = target.clone();
        Callback::from(move |id| target.set(id))
    };
    let on_close = guarded_close(props.on_close.clone(), in_flight.clone());
    let on_cancel = on_close.reform(|_: MouseEvent| ());
    let on_submit = {
        let target = target.clone();
        let entries = props.entries.clone();
        let pending = pending.clone();
        let in_flight = in_flight.clone();
        let on_finished = props.on_finished.clone();
        let error = error.clone();
        Callback::from(move |event: SubmitEvent| {
            event.prevent_default();
            let Some(id) = (*target).clone() else {
                return;
            };
            if *in_flight.borrow() || entries.is_empty() || entries.len() > 100 {
                return;
            }
            *in_flight.borrow_mut() = true;
            pending.set(true);
            error.set(None);
            let entries = entries.clone();
            let in_flight = in_flight.clone();
            let pending = pending.clone();
            let on_finished = on_finished.clone();
            let error = error.clone();
            spawn_local(async move {
                let result = api::move_notes(&id, &entries).await;
                *in_flight.borrow_mut() = false;
                pending.set(false);
                match result {
                    Err(failure) if !failure.is_stale() => error.set(Some(failure)),
                    result => on_finished.emit(result),
                }
            });
        })
    };
    let count = props.entries.len();
    html! {
        <Modal title={if count == 1 { "Move note".into() } else { format!("Move {count} notes") }} {on_close}>
            <form class="directory-form" onsubmit={on_submit}>
                <DirectoryPicker disabled={*pending} current={props.current.clone()} {on_target} />
                { directory_error(error.as_ref()) }
                <div class="app-modal-actions">
                    <button type="button" class="btn btn-ghost" disabled={*pending} onclick={on_cancel}>{ "Cancel" }</button>
                    <button type="submit" class="btn btn-primary" disabled={*pending || target.is_none() || count == 0 || count > 100}>
                        { if *pending { "Moving…" } else { "Move here" } }
                    </button>
                </div>
            </form>
        </Modal>
    }
}

fn guarded_close(callback: Callback<()>, in_flight: Rc<std::cell::RefCell<bool>>) -> Callback<()> {
    Callback::from(move |_| {
        if !*in_flight.borrow() {
            callback.emit(());
        }
    })
}

fn directory_error(error: Option<&DirectoryError>) -> Html {
    match error {
        Some(error) => html! {
            <Alert variant={Some("error".to_string())}><span>{ error.to_string() }</span></Alert>
        },
        None => html! {},
    }
}

#[derive(Properties, PartialEq)]
pub struct DirectoryDialogProps {
    pub action: DirectoryAction,
    pub on_close: Callback<()>,
    pub on_finished: Callback<Result<(), DirectoryError>>,
}

#[function_component(DirectoryDialog)]
pub fn directory_dialog(props: &DirectoryDialogProps) -> Html {
    let (title, original_name, original_description) = match &props.action {
        DirectoryAction::Create { .. } => ("Create directory", "", ""),
        DirectoryAction::Edit(directory) => (
            "Edit directory",
            directory.name.as_str(),
            directory.description.as_str(),
        ),
        DirectoryAction::Move(_) => ("Move directory", "", ""),
        DirectoryAction::Delete { .. } => ("Delete directory", "", ""),
    };
    let name = use_state(|| original_name.to_owned());
    let description = use_state(|| original_description.to_owned());
    let target = use_state_eq(|| None::<String>);
    let pending = use_state(|| false);
    let error = use_state(|| None::<DirectoryError>);
    let in_flight = use_mut_ref(|| false);
    let on_close = guarded_close(props.on_close.clone(), in_flight.clone());
    let on_cancel = on_close.reform(|_: MouseEvent| ());
    let on_target = {
        let target = target.clone();
        Callback::from(move |id| target.set(id))
    };
    let valid = match &props.action {
        DirectoryAction::Create { .. } | DirectoryAction::Edit(_) => !name.trim().is_empty(),
        DirectoryAction::Move(_) => target.is_some(),
        DirectoryAction::Delete { counts, .. } => counts.is_empty(),
    };
    let on_submit = {
        let pending = pending.clone();
        let in_flight = in_flight.clone();
        let error = error.clone();
        let name = name.clone();
        let description = description.clone();
        let target = target.clone();
        let action = props.action.clone();
        let on_finished = props.on_finished.clone();
        Callback::from(move |event: SubmitEvent| {
            event.prevent_default();
            if *in_flight.borrow() || !valid {
                return;
            }
            *in_flight.borrow_mut() = true;
            pending.set(true);
            error.set(None);
            let action = action.clone();
            let name = (*name).clone();
            let description = (*description).clone();
            let target = (*target).clone();
            let pending = pending.clone();
            let in_flight = in_flight.clone();
            let error = error.clone();
            let on_finished = on_finished.clone();
            spawn_local(async move {
                let result = match action {
                    DirectoryAction::Create { parent_id } => {
                        api::create_directory(parent_id.as_deref(), &name, &description)
                            .await
                            .map(|_| ())
                    }
                    DirectoryAction::Edit(directory) => {
                        api::edit_directory(&directory, &name, &description)
                            .await
                            .map(|_| ())
                    }
                    DirectoryAction::Move(directory) => match target {
                        Some(id) => api::move_directory(&directory, &id).await.map(|_| ()),
                        None => return,
                    },
                    DirectoryAction::Delete { directory, .. } => {
                        api::delete_directory(&directory).await
                    }
                };
                *in_flight.borrow_mut() = false;
                pending.set(false);
                match result {
                    Err(failure) if !failure.is_stale() => error.set(Some(failure)),
                    result => on_finished.emit(result),
                }
            });
        })
    };
    let on_name = {
        let name = name.clone();
        Callback::from(move |event: InputEvent| {
            name.set(event.target_unchecked_into::<HtmlInputElement>().value())
        })
    };
    let on_description = {
        let description = description.clone();
        Callback::from(move |event: InputEvent| {
            description.set(event.target_unchecked_into::<HtmlTextAreaElement>().value())
        })
    };
    let deleting = matches!(props.action, DirectoryAction::Delete { .. });
    html! {
        <Modal title={title.to_owned()} {on_close}>
            <form class="directory-form" onsubmit={on_submit}>
                { match &props.action {
                    DirectoryAction::Create { .. } | DirectoryAction::Edit(_) => html! {
                        <>
                            <label>
                                { "Directory name" }
                                <input type="text" class="input" required=true disabled={*pending} value={(*name).clone()} oninput={on_name} />
                            </label>
                            <label>
                                { "Description (Markdown)" }
                                <textarea class="textarea" rows="5" disabled={*pending} value={(*description).clone()} oninput={on_description} />
                            </label>
                        </>
                    },
                    DirectoryAction::Move(directory) => html! {
                        <DirectoryPicker disabled={*pending} excluded={directory.id.clone()}
                            current={directory.parent_id.clone()} {on_target} />
                    },
                    DirectoryAction::Delete { directory, counts } => html! {
                        if counts.is_empty() {
                            <p>{ format!("Delete “{}”?", directory.name) }</p>
                        } else {
                            <p>{ counts.describe() }</p>
                            <p>{ "Move all subdirectories and notes before deleting this directory." }</p>
                        }
                    },
                } }
                { directory_error(error.as_ref()) }
                <div class="app-modal-actions">
                    <button type="button" class="btn btn-ghost" disabled={*pending} onclick={on_cancel}>{ "Cancel" }</button>
                    <button type="submit" class={classes!("btn", if deleting { "btn-error" } else { "btn-primary" })}
                        disabled={*pending || !valid}>
                        { if *pending { "Working…" } else if matches!(props.action, DirectoryAction::Move(_)) { "Move here" }
                            else if matches!(props.action, DirectoryAction::Edit(_)) { "Save changes" } else { title } }
                    </button>
                </div>
            </form>
        </Modal>
    }
}
