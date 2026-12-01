use std::{cell::Cell, collections::HashSet, ops::Deref, rc::Rc};

use web_sys::HtmlInputElement;
use yew::prelude::*;
use yew_duskmoon::Alert;
use yew_router::prelude::*;

use crate::api;
use crate::components::directories::MoveNotesDialog;
use crate::components::{icons, Modal};
use crate::routes::{NotesQueryParams, Route};
use crate::state::{
    stale_retry_blocked, DeletedNoteSummary, StaleRevisionGate, StaleRevisionGateAction,
};

#[derive(Clone, PartialEq)]
enum RestoreTarget {
    Single { id: String, title: String },
    Batch { ids: Vec<String> },
}

impl RestoreTarget {
    fn ids(&self) -> Vec<String> {
        match self {
            Self::Single { id, .. } => vec![id.clone()],
            Self::Batch { ids } => ids.clone(),
        }
    }
}

#[derive(Clone, PartialEq)]
enum DeleteTarget {
    Single { id: String, title: String },
    Batch { ids: Vec<String> },
}

impl DeleteTarget {
    fn ids(&self) -> Vec<String> {
        match self {
            Self::Single { id, .. } => vec![id.clone()],
            Self::Batch { ids } => ids.clone(),
        }
    }

    fn modal_copy(&self) -> (String, String, String) {
        match self {
            Self::Single { title, .. } => (
                "Delete note permanently".to_string(),
                format!(
                    "Permanently delete the note \u{201c}{title}\u{201d}? This cannot be undone."
                ),
                "Delete permanently".to_string(),
            ),
            Self::Batch { ids } => {
                let noun = if ids.len() == 1 { "note" } else { "notes" };
                (
                    "Delete selected notes permanently".to_string(),
                    format!(
                        "Permanently delete {} selected {noun}? This cannot be undone.",
                        ids.len()
                    ),
                    format!("Delete {} {noun}", ids.len()),
                )
            }
        }
    }

    fn is_batch(&self) -> bool {
        matches!(self, Self::Batch { .. })
    }
}

fn selected_note_ids(notes: &[DeletedNoteSummary], selected: &HashSet<String>) -> Vec<String> {
    notes
        .iter()
        .filter(|note| selected.contains(&note.id))
        .map(|note| note.id.clone())
        .collect()
}

fn reconcile_delete_selection(
    selected: &HashSet<String>,
    attempted: &[String],
    failed: &HashSet<String>,
) -> HashSet<String> {
    let attempted = attempted.iter().map(String::as_str).collect::<HashSet<_>>();
    selected
        .iter()
        .filter(|id| !attempted.contains(id.as_str()) || failed.contains(*id))
        .cloned()
        .collect()
}

#[derive(Clone, Default, PartialEq)]
struct SelectionState(HashSet<String>);

impl Deref for SelectionState {
    type Target = HashSet<String>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

enum SelectionAction {
    Replace(HashSet<String>),
    RetainVisible(HashSet<String>),
    Toggle {
        id: String,
        selected: bool,
    },
    Remove(Vec<String>),
    ReconcileDelete {
        attempted: Vec<String>,
        failed: HashSet<String>,
    },
}

impl Reducible for SelectionState {
    type Action = SelectionAction;

    fn reduce(self: Rc<Self>, action: Self::Action) -> Rc<Self> {
        let mut next = self.0.clone();
        match action {
            SelectionAction::Replace(replacement) => next = replacement,
            SelectionAction::RetainVisible(visible) => {
                next.retain(|id| visible.contains(id));
            }
            SelectionAction::Toggle { id, selected } => {
                if selected {
                    next.insert(id);
                } else {
                    next.remove(&id);
                }
            }
            SelectionAction::Remove(ids) => {
                for id in ids {
                    next.remove(&id);
                }
            }
            SelectionAction::ReconcileDelete { attempted, failed } => {
                next = reconcile_delete_selection(&next, &attempted, &failed);
            }
        }
        Self(next).into()
    }
}

fn batch_delete_failure_message(total: usize, failed: usize) -> Option<String> {
    let selected_noun = if total == 1 { "note" } else { "notes" };
    let failed_noun = if failed == 1 { "note" } else { "notes" };
    let remain = if failed == 1 { "remains" } else { "remain" };
    (failed > 0).then(|| format!(
        "Deleted {} of {total} selected {selected_noun}; {failed} failed. Failed {failed_noun} still in Trash {remain} selected.",
        total.saturating_sub(failed)
    ))
}

#[function_component(TrashPage)]
pub fn trash_page() -> Html {
    let notes = use_state(Vec::<DeletedNoteSummary>::new);
    let selected = use_reducer(SelectionState::default);
    let loading = use_state(|| true);
    let error = use_state(|| None::<String>);
    let move_entries = use_state(|| None::<Vec<api::MoveNoteEntry>>);
    let move_notice = use_state(|| None::<(bool, String)>);
    let delete_target = use_state(|| None::<DeleteTarget>);
    let restore_target = use_state(|| None::<RestoreTarget>);
    let deleting = use_state(|| false);
    let restoring = use_state(|| false);
    let batch_delete_error = use_state(|| None::<String>);
    let stale_revision_gate = use_reducer(StaleRevisionGate::default);
    let refresh_tick = use_state(|| 0usize);
    let select_all_ref = use_node_ref();
    let (scope, invalid_scope) = use_location()
        .map(|location| {
            let state = crate::pages::notes::parse_notes_query(location.query_str());
            (state.scope, state.invalid_scope)
        })
        .unwrap_or_default();

    {
        let notes = notes.clone();
        let selected = selected.clone();
        let loading = loading.clone();
        let error = error.clone();
        let batch_delete_error = batch_delete_error.clone();
        let stale_revision_gate = stale_revision_gate.clone();
        use_effect_with(
            (*refresh_tick, scope.clone(), invalid_scope),
            move |(_, scope, invalid_scope)| {
                let active = Rc::new(Cell::new(true));
                let request_active = active.clone();
                let scope = scope.clone();
                let invalid_scope = *invalid_scope;
                let refresh_epoch = stale_revision_gate.refresh_epoch();
                loading.set(true);
                error.set(None);
                wasm_bindgen_futures::spawn_local(async move {
                    let result = if invalid_scope {
                        Err("Invalid directory scope in URL.".to_owned())
                    } else {
                        api::list_deleted_notes(&scope).await
                    };
                    if !request_active.get() {
                        return;
                    }
                    match result {
                        Ok(next) => {
                            let visible = next
                                .iter()
                                .map(|note| note.id.clone())
                                .collect::<HashSet<_>>();
                            selected.dispatch(SelectionAction::RetainVisible(visible));
                            notes.set(next);
                            error.set(None);
                            batch_delete_error.set(None);
                            stale_revision_gate.dispatch(
                                StaleRevisionGateAction::RefreshFinished {
                                    started_epoch: refresh_epoch,
                                    succeeded: true,
                                },
                            );
                        }
                        Err(message) => {
                            notes.set(Vec::new());
                            stale_revision_gate.dispatch(
                                StaleRevisionGateAction::RefreshFinished {
                                    started_epoch: refresh_epoch,
                                    succeeded: false,
                                },
                            );
                            error.set(Some(message));
                        }
                    }
                    loading.set(false);
                });
                move || active.set(false)
            },
        );
    }

    {
        let select_all_ref = select_all_ref.clone();
        let selected_count = selected.len();
        let note_count = notes.len();
        use_effect_with(
            (selected_count, note_count),
            move |(selected_count, note_count)| {
                if let Some(input) = select_all_ref.cast::<HtmlInputElement>() {
                    input.set_indeterminate(*selected_count > 0 && *selected_count < *note_count);
                }
                || ()
            },
        );
    }

    let on_refresh = {
        let refresh_tick = refresh_tick.clone();
        let batch_delete_error = batch_delete_error.clone();
        Callback::from(move |_| {
            batch_delete_error.set(None);
            refresh_tick.set((*refresh_tick).saturating_add(1));
        })
    };

    let on_move = {
        let move_entries = move_entries.clone();
        let move_notice = move_notice.clone();
        let selected = selected.clone();
        let notes = notes.clone();
        Callback::from(move |_| {
            let entries = notes
                .iter()
                .filter(|note| selected.contains(&note.id))
                .map(|note| api::MoveNoteEntry {
                    note_id: note.id.clone(),
                    expected_placement_revision: note.location.placement_revision,
                })
                .collect::<Vec<_>>();
            if !entries.is_empty() && entries.len() <= 100 {
                move_notice.set(None);
                move_entries.set(Some(entries));
            }
        })
    };

    let move_dialog = move_entries.as_ref().map(|entries| {
        let on_close = {
            let move_entries = move_entries.clone();
            Callback::from(move |_| move_entries.set(None))
        };
        let on_finished = {
            let move_entries = move_entries.clone();
            let refresh_tick = refresh_tick.clone();
            let move_notice = move_notice.clone();
            let selected = selected.clone();
            let loading = loading.clone();
            Callback::from(move |result: Result<(), api::DirectoryError>| {
                move_entries.set(None);
                selected.dispatch(SelectionAction::Replace(HashSet::new()));
                let stale = result.is_err();
                let message = if stale {
                    "The note placement changed. The latest state is loading. Review it before retrying."
                } else {
                    "Selected notes moved within Trash."
                };
                move_notice.set(Some((stale, message.to_owned())));
                loading.set(true);
                refresh_tick.set((*refresh_tick).saturating_add(1));
            })
        };
        html! { <MoveNotesDialog entries={entries.clone()} {on_close} {on_finished} /> }
    });

    let on_select_all = {
        let notes = notes.clone();
        let selected = selected.clone();
        Callback::from(move |event: Event| {
            let input: HtmlInputElement = event.target_unchecked_into();
            if input.checked() {
                selected.dispatch(SelectionAction::Replace(
                    notes.iter().map(|note| note.id.clone()).collect(),
                ));
            } else {
                selected.dispatch(SelectionAction::Replace(HashSet::new()));
            }
        })
    };

    let open_batch_restore = {
        let notes = notes.clone();
        let selected = selected.clone();
        let restore_target = restore_target.clone();
        let stale_revision_gate = stale_revision_gate.clone();
        Callback::from(move |_| {
            if stale_revision_gate.blocked() {
                return;
            }
            let ids = notes
                .iter()
                .filter(|note| selected.contains(&note.id))
                .map(|note| note.id.clone())
                .collect::<Vec<_>>();
            if !ids.is_empty() {
                restore_target.set(Some(RestoreTarget::Batch { ids }));
            }
        })
    };

    let open_batch_delete = {
        let notes = notes.clone();
        let selected = selected.clone();
        let delete_target = delete_target.clone();
        let error = error.clone();
        let batch_delete_error = batch_delete_error.clone();
        let stale_revision_gate = stale_revision_gate.clone();
        Callback::from(move |_| {
            if stale_revision_gate.blocked() {
                return;
            }
            let ids = selected_note_ids(&notes, &selected);
            error.set(None);
            batch_delete_error.set(None);
            if !ids.is_empty() {
                delete_target.set(Some(DeleteTarget::Batch { ids }));
            }
        })
    };

    let restore_modal = match (*restore_target).clone() {
        None => html! {},
        Some(target) => {
            let ids = target.ids();
            let (modal_title, message, confirm_label) = match &target {
                RestoreTarget::Single { title, .. } => (
                    "Restore note".to_string(),
                    format!("Restore the note \u{201c}{title}\u{201d} to Notes?"),
                    "Restore note".to_string(),
                ),
                RestoreTarget::Batch { ids } => (
                    "Restore selected notes".to_string(),
                    format!("Restore {} selected notes to Notes?", ids.len()),
                    format!("Restore {} notes", ids.len()),
                ),
            };
            let on_close = {
                let restore_target = restore_target.clone();
                let restoring = restoring.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_: ()| {
                    if !*restoring {
                        restore_target.set(None);
                        stale_revision_gate.dispatch(StaleRevisionGateAction::Dismiss);
                    }
                })
            };
            let on_cancel = {
                let restore_target = restore_target.clone();
                let restoring = restoring.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_| {
                    if !*restoring {
                        restore_target.set(None);
                        stale_revision_gate.dispatch(StaleRevisionGateAction::Dismiss);
                    }
                })
            };
            let on_confirm = {
                let restore_target = restore_target.clone();
                let restoring = restoring.clone();
                let selected = selected.clone();
                let error = error.clone();
                let refresh_tick = refresh_tick.clone();
                let notes = notes.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_| {
                    if stale_retry_blocked(*restoring, stale_revision_gate.blocked()) {
                        return;
                    }
                    restoring.set(true);
                    let restore_target = restore_target.clone();
                    let restoring = restoring.clone();
                    let selected = selected.clone();
                    let error = error.clone();
                    let refresh_tick = refresh_tick.clone();
                    let ids = ids.clone();
                    let notes = notes.clone();
                    let stale_revision_gate = stale_revision_gate.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        let selected_notes = ids
                            .iter()
                            .filter_map(|id| notes.iter().find(|note| &note.id == id).cloned())
                            .collect::<Vec<_>>();
                        match api::restore_deleted_notes(&selected_notes).await {
                            Ok(()) => {
                                selected.dispatch(SelectionAction::Remove(ids.clone()));
                                restore_target.set(None);
                                refresh_tick.set((*refresh_tick).saturating_add(1));
                            }
                            Err(message) => {
                                if message.is_stale_revision() {
                                    stale_revision_gate.dispatch(StaleRevisionGateAction::Conflict);
                                } else {
                                    error.set(Some(message.to_string()));
                                }
                            }
                        }
                        restoring.set(false);
                    });
                })
            };
            let on_reload = {
                let restore_target = restore_target.clone();
                let refresh_tick = refresh_tick.clone();
                Callback::from(move |_| {
                    restore_target.set(None);
                    refresh_tick.set((*refresh_tick).saturating_add(1));
                })
            };
            html! {
                <Modal title={modal_title} on_close={on_close}>
                    <p>{ message }</p>
                    if stale_revision_gate.conflict_notice_visible() {
                        <Alert variant={Some("error".to_string())}>
                            <span>{ "Trash changed after it was loaded. Reload Trash before retrying this mutation." }</span>
                        </Alert>
                    }
                    <div class="app-modal-actions">
                        if error.is_some() || stale_revision_gate.conflict_notice_visible() {
                            <button type="button" class="btn btn-outline" onclick={on_reload}>{ "Reload Trash" }</button>
                        }
                        <button type="button" class="btn btn-ghost" onclick={on_cancel} disabled={*restoring}>
                            { "Cancel" }
                        </button>
                        <button type="button" class="btn btn-primary" onclick={on_confirm} disabled={stale_retry_blocked(*restoring, stale_revision_gate.blocked())}>
                            { if *restoring { "Restoring...".to_string() } else { confirm_label } }
                        </button>
                    </div>
                </Modal>
            }
        }
    };

    let delete_modal = match (*delete_target).clone() {
        None => html! {},
        Some(target) => {
            let ids = target.ids();
            let is_batch = target.is_batch();
            let (modal_title, message, confirm_label) = target.modal_copy();
            let on_close = {
                let delete_target = delete_target.clone();
                let deleting = deleting.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_: ()| {
                    if !*deleting {
                        delete_target.set(None);
                        stale_revision_gate.dispatch(StaleRevisionGateAction::Dismiss);
                    }
                })
            };
            let on_cancel = {
                let delete_target = delete_target.clone();
                let deleting = deleting.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_| {
                    if !*deleting {
                        delete_target.set(None);
                        stale_revision_gate.dispatch(StaleRevisionGateAction::Dismiss);
                    }
                })
            };
            let on_confirm = {
                let delete_target = delete_target.clone();
                let deleting = deleting.clone();
                let error = error.clone();
                let batch_delete_error = batch_delete_error.clone();
                let selected = selected.clone();
                let refresh_tick = refresh_tick.clone();
                let notes = notes.clone();
                let stale_revision_gate = stale_revision_gate.clone();
                Callback::from(move |_| {
                    if *deleting || stale_revision_gate.blocked() {
                        return;
                    }
                    deleting.set(true);
                    let delete_target = delete_target.clone();
                    let deleting = deleting.clone();
                    let error = error.clone();
                    let batch_delete_error = batch_delete_error.clone();
                    let selected = selected.clone();
                    let refresh_tick = refresh_tick.clone();
                    let ids = ids.clone();
                    let notes = notes.clone();
                    let stale_revision_gate = stale_revision_gate.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        if is_batch {
                            let mut failed = HashSet::new();
                            let mut conflict = false;
                            for id in &ids {
                                let Some(revision) = notes
                                    .iter()
                                    .find(|note| &note.id == id)
                                    .map(|note| note.revision)
                                else {
                                    failed.insert(id.clone());
                                    continue;
                                };
                                if let Err(delete_error) =
                                    api::permanently_delete_note(id, revision).await
                                {
                                    conflict |= delete_error.is_stale_revision();
                                    failed.insert(id.clone());
                                }
                            }
                            let failed_count = failed.len();
                            let failed_ids = ids
                                .iter()
                                .filter(|id| failed.contains(*id))
                                .cloned()
                                .collect::<Vec<_>>();
                            selected.dispatch(SelectionAction::ReconcileDelete {
                                attempted: ids.clone(),
                                failed,
                            });
                            batch_delete_error.set(if conflict {
                                None
                            } else {
                                batch_delete_failure_message(ids.len(), failed_count)
                            });
                            if conflict {
                                stale_revision_gate.dispatch(StaleRevisionGateAction::Conflict);
                            }
                            if failed_count == 0 {
                                delete_target.set(None);
                            } else {
                                delete_target.set(Some(DeleteTarget::Batch { ids: failed_ids }));
                            }
                            deleting.set(false);
                        } else {
                            let revision = notes
                                .iter()
                                .find(|note| note.id == ids[0])
                                .map(|note| note.revision);
                            let Some(revision) = revision else {
                                error.set(Some("The selected note is no longer in Trash.".into()));
                                deleting.set(false);
                                return;
                            };
                            match api::permanently_delete_note(&ids[0], revision).await {
                                Ok(()) => {
                                    delete_target.set(None);
                                    refresh_tick.set((*refresh_tick).saturating_add(1));
                                }
                                Err(message) => {
                                    if message.is_stale_revision() {
                                        stale_revision_gate
                                            .dispatch(StaleRevisionGateAction::Conflict);
                                    } else {
                                        error.set(Some(message.to_string()));
                                    }
                                }
                            }
                            deleting.set(false);
                        }
                    });
                })
            };
            let on_reload = {
                let delete_target = delete_target.clone();
                let refresh_tick = refresh_tick.clone();
                Callback::from(move |_| {
                    delete_target.set(None);
                    refresh_tick.set((*refresh_tick).saturating_add(1));
                })
            };
            html! {
                <Modal title={modal_title} on_close={on_close}>
                    <p>{ message }</p>
                    if stale_revision_gate.conflict_notice_visible() {
                        <Alert variant={Some("error".to_string())}>
                            <span>{ "Trash changed after it was loaded. Reload Trash before retrying this mutation." }</span>
                        </Alert>
                    }
                    <div class="app-modal-actions">
                        if error.is_some() || batch_delete_error.is_some() || stale_revision_gate.conflict_notice_visible() {
                            <button type="button" class="btn btn-outline" onclick={on_reload}>{ "Reload Trash" }</button>
                        }
                        <button type="button" class="btn btn-ghost" onclick={on_cancel} disabled={*deleting}>
                            { "Cancel" }
                        </button>
                        <button type="button" class="btn btn-error" onclick={on_confirm} disabled={stale_retry_blocked(*deleting, stale_revision_gate.blocked())}>
                            { if *deleting { "Deleting...".to_string() } else { confirm_label } }
                        </button>
                    </div>
                </Modal>
            }
        }
    };

    html! {
        <section class="stack">
            <div class="stack" inert={move_entries.is_some()}>
            <div class="page-head">
                <div>
                    <h2 class="page-title">{ "Trash" }</h2>
                    <p class="page-hint">{ "Notes in Trash are automatically and permanently deleted after 90 days." }</p>
                    if scope != api::NoteScope::All {
                        <p class="page-hint">{ "Showing Trash for the selected directory." }</p>
                    }
                </div>
                <div class="row-actions">
                    if let api::NoteScope::Directory { id, .. } = &scope {
                        <Link<Route, NotesQueryParams> to={Route::Notes} query={Some(NotesQueryParams {
                            scope: Some("directory".into()), directory_id: Some(id.clone()),
                            ..NotesQueryParams::default()
                        })} classes={classes!("btn", "btn-outline")}>{ "Back to directory" }</Link<Route, NotesQueryParams>>
                    }
                    if scope != api::NoteScope::All || invalid_scope {
                        <Link<Route> to={Route::Trash} classes={classes!("btn", "btn-outline")}>
                            { "All Trash" }
                        </Link<Route>>
                    }
                    <button type="button" class="btn btn-ghost btn-icon" title="Refresh" aria-label="Refresh Trash" onclick={on_refresh}>
                        { icons::refresh() }
                    </button>
                </div>
            </div>

            if let Some(message) = &*error {
                <Alert variant={Some("error".to_string())}><span>{ message.clone() }</span></Alert>
            }

            if let Some(message) = &*batch_delete_error {
                <Alert variant={Some("error".to_string())}><span>{ message.clone() }</span></Alert>
            }

            if let Some((stale, message)) = &*move_notice {
                <Alert variant={Some(if *stale { "warning" } else { "success" }.to_string())}>
                    <span role="status">{ message.clone() }</span>
                </Alert>
            }

            if stale_revision_gate.conflict_notice_visible() {
                <Alert variant={Some("error".to_string())}>
                    <span>{ "Trash changed after it was loaded. Reload Trash before retrying mutations." }</span>
                </Alert>
            }

            if *loading {
                <p class="loading">{ "Loading..." }</p>
            } else if notes.is_empty() && error.is_none() {
                <p class="empty">{ "Trash is empty." }</p>
            } else if error.is_none() {
                <div class="trash-toolbar">
                    <span class="trash-selection-count" role="status">
                        { format!("{} selected", selected.len()) }
                    </span>
                    <div class="row-actions">
                        <button type="button" class="btn btn-outline" onclick={on_move}
                            disabled={selected.is_empty() || selected.len() > 100 || *restoring || *deleting || stale_revision_gate.blocked()}
                            title={(selected.len() > 100).then_some("Select at most 100 notes to move at a time")}>
                            { "Move selected" }
                        </button>
                        <button
                            type="button"
                            class="btn btn-primary"
                            disabled={selected.is_empty() || *restoring || *deleting || stale_revision_gate.blocked()}
                            onclick={open_batch_restore}
                        >
                            { icons::restore() }
                            <span>{ "Restore selected" }</span>
                        </button>
                        <button
                            type="button"
                            class="btn btn-error"
                            disabled={selected.is_empty() || *restoring || *deleting || stale_revision_gate.blocked()}
                            onclick={open_batch_delete}
                        >
                            { icons::trash() }
                            <span>{ "Delete selected" }</span>
                        </button>
                    </div>
                </div>
                { trash_table(
                    &notes,
                    &selected,
                    &restore_target,
                    &delete_target,
                    &error,
                    &batch_delete_error,
                    stale_revision_gate.blocked(),
                    *deleting,
                    *restoring,
                    &select_all_ref,
                    on_select_all,
                ) }
            }
            </div>
            { move_dialog.unwrap_or_default() }
            { restore_modal }
            { delete_modal }
        </section>
    }
}

fn trash_table(
    notes: &[DeletedNoteSummary],
    selected: &UseReducerHandle<SelectionState>,
    restore_target: &UseStateHandle<Option<RestoreTarget>>,
    delete_target: &UseStateHandle<Option<DeleteTarget>>,
    error: &UseStateHandle<Option<String>>,
    batch_delete_error: &UseStateHandle<Option<String>>,
    stale_revision_blocked: bool,
    deleting: bool,
    restoring: bool,
    select_all_ref: &NodeRef,
    on_select_all: Callback<Event>,
) -> Html {
    let all_selected = !notes.is_empty() && selected.len() == notes.len();
    let mutations_disabled = deleting || restoring || stale_revision_blocked;
    html! {
        <div class="table-scroll">
            <table class="table note-table">
                <thead>
                    <tr>
                        <th class="col-select">
                            <input
                                ref={select_all_ref.clone()}
                                type="checkbox"
                                class="checkbox checkbox-primary"
                                checked={all_selected}
                                onchange={on_select_all}
                                aria-label="Select all trashed notes"
                            />
                        </th>
                        <th class="col-title">{ "Title" }</th>
                        <th>{ "Labels" }</th>
                        <th class="col-time">{ "Moved to Trash" }</th>
                        <th class="col-actions">{ "Actions" }</th>
                    </tr>
                </thead>
                <tbody>
                    { for notes.iter().map(|note| {
                        let on_select = {
                            let selected = selected.clone();
                            let id = note.id.clone();
                            Callback::from(move |event: Event| {
                                let input: HtmlInputElement = event.target_unchecked_into();
                                selected.dispatch(SelectionAction::Toggle {
                                    id: id.clone(),
                                    selected: input.checked(),
                                });
                            })
                        };
                        let on_restore = {
                            let restore_target = restore_target.clone();
                            let id = note.id.clone();
                            let title = note.title.clone();
                            Callback::from(move |_| {
                                if mutations_disabled {
                                    return;
                                }
                                restore_target.set(Some(RestoreTarget::Single {
                                    id: id.clone(),
                                    title: title.clone(),
                                }))
                            })
                        };
                        let on_delete = {
                            let delete_target = delete_target.clone();
                            let error = error.clone();
                            let batch_delete_error = batch_delete_error.clone();
                            let id = note.id.clone();
                            let title = note.title.clone();
                            Callback::from(move |_| {
                                if mutations_disabled {
                                    return;
                                }
                                error.set(None);
                                batch_delete_error.set(None);
                                delete_target.set(Some(DeleteTarget::Single {
                                    id: id.clone(),
                                    title: title.clone(),
                                }));
                            })
                        };
                        html! {
                            <tr key={note.id.clone()}>
                                <td class="col-select">
                                    <input
                                        type="checkbox"
                                        class="checkbox checkbox-primary"
                                        checked={selected.contains(&note.id)}
                                        onchange={on_select}
                                        aria-label={format!("Select {}", note.title)}
                                    />
                                </td>
                                <td class="col-title trash-note-title">{ note.title.clone() }</td>
                                <td>
                                    <div class="applied-labels">
                                        { for note.labels.iter().map(|(key, value)| html! {
                                            <span class="chip chip-primary note-label-chip" title={format!("{key}: {value}")}>
                                                { format!("{key}: {value}") }
                                            </span>
                                        }) }
                                    </div>
                                </td>
                                <td class="col-time">{ format_timestamp(note.deleted_at) }</td>
                                <td class="col-actions">
                                    <div class="row-actions">
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-icon"
                                            title="Restore"
                                            aria-label={format!("Restore {}", note.title)}
                                            onclick={on_restore}
                                            disabled={mutations_disabled}
                                        >
                                            { icons::restore() }
                                            <span class="sr-only">{ "Restore" }</span>
                                        </button>
                                        <button
                                            type="button"
                                            class="btn btn-ghost btn-icon icon-danger"
                                            title="Delete permanently"
                                            aria-label={format!("Delete {} permanently", note.title)}
                                            onclick={on_delete}
                                            disabled={mutations_disabled}
                                        >
                                            { icons::trash() }
                                            <span class="sr-only">{ "Delete permanently" }</span>
                                        </button>
                                    </div>
                                </td>
                            </tr>
                        }
                    }) }
                </tbody>
            </table>
        </div>
    }
}

fn format_timestamp(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(test)]
mod tests {
    use super::{
        batch_delete_failure_message, reconcile_delete_selection, selected_note_ids, DeleteTarget,
        DeletedNoteSummary, SelectionAction, SelectionState,
    };
    use std::{collections::HashSet, rc::Rc};
    use yew::Reducible;

    fn note(id: &str) -> DeletedNoteSummary {
        DeletedNoteSummary {
            id: id.to_string(),
            title: format!("Note {id}"),
            labels: vec![],
            created_at: 0,
            updated_at: 0,
            deleted_at: 0,
            revision: 1,
            location: Default::default(),
        }
    }

    #[test]
    fn selected_note_ids_follows_visible_note_order() {
        let notes = vec![note("third"), note("second"), note("first")];
        let selected = HashSet::from(["first".to_string(), "third".to_string()]);

        assert_eq!(selected_note_ids(&notes, &selected), ["third", "first"]);
    }

    #[test]
    fn reconcile_delete_selection_keeps_failed_and_new_selection() {
        let selected = HashSet::from([
            "deleted".to_string(),
            "failed".to_string(),
            "new-selection".to_string(),
        ]);
        let attempted = vec!["deleted".to_string(), "failed".to_string()];
        let failed = HashSet::from(["failed".to_string()]);

        assert_eq!(
            reconcile_delete_selection(&selected, &attempted, &failed),
            HashSet::from(["failed".to_string(), "new-selection".to_string()])
        );
    }

    #[test]
    fn selection_reducer_reconciles_batch_delete_against_latest_selection() {
        let state = Rc::new(SelectionState(HashSet::from([
            "deleted".to_string(),
            "failed".to_string(),
        ])));
        let state = state.reduce(SelectionAction::Toggle {
            id: "new-selection".to_string(),
            selected: true,
        });
        let state = state.reduce(SelectionAction::ReconcileDelete {
            attempted: vec!["deleted".to_string(), "failed".to_string()],
            failed: HashSet::from(["failed".to_string()]),
        });

        assert_eq!(
            **state,
            HashSet::from(["failed".to_string(), "new-selection".to_string()])
        );
    }

    #[test]
    fn batch_delete_failure_message_reports_failures() {
        assert_eq!(batch_delete_failure_message(5, 0), None);
        assert_eq!(
            batch_delete_failure_message(1, 1),
            Some(
                "Deleted 0 of 1 selected note; 1 failed. Failed note still in Trash remains selected."
                    .to_string()
            )
        );
        assert_eq!(
            batch_delete_failure_message(5, 2),
            Some(
                "Deleted 3 of 5 selected notes; 2 failed. Failed notes still in Trash remain selected."
                    .to_string()
            )
        );
    }

    #[test]
    fn batch_delete_target_has_irreversible_count_copy() {
        let target = DeleteTarget::Batch {
            ids: vec!["one".to_string(), "two".to_string()],
        };

        assert_eq!(target.ids(), ["one", "two"]);
        assert_eq!(
            target.modal_copy(),
            (
                "Delete selected notes permanently".to_string(),
                "Permanently delete 2 selected notes? This cannot be undone.".to_string(),
                "Delete 2 notes".to_string(),
            )
        );
    }

    #[test]
    fn one_item_batch_delete_target_uses_singular_count_copy() {
        let target = DeleteTarget::Batch {
            ids: vec!["one".to_string()],
        };

        assert_eq!(
            target.modal_copy(),
            (
                "Delete selected notes permanently".to_string(),
                "Permanently delete 1 selected note? This cannot be undone.".to_string(),
                "Delete 1 note".to_string(),
            )
        );
    }
}
