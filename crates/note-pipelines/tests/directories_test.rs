mod support;

use note_core::{Directory, DirectoryScope, NoteLocation, ROOT_DIRECTORY_ID};
use note_pipelines::*;
use note_storage::StorageBackend;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

async fn directory(ctx: &Context, parent: Option<&str>, name: &str) -> Directory {
    create_directory(
        ctx,
        CreateDirectoryInput {
            parent_id: parent.map(str::to_owned),
            name: name.into(),
            description: Some(format!("**{name}**")),
        },
    )
    .await
    .unwrap()
}

fn note_input(title: &str, label: &str) -> SaveNoteInput {
    SaveNoteInput {
        title: title.into(),
        content: "quartz specimen".into(),
        attachments: vec![],
        labels: vec![("kind".into(), label.into())],
    }
}

fn entry(id: &str, revision: i64) -> MoveNoteEntry {
    MoveNoteEntry {
        note_id: id.into(),
        expected_placement_revision: revision,
    }
}

fn parent_patch(parent: &str) -> PatchDirectoryInput {
    PatchDirectoryInput {
        expected_revision: 1,
        parent_id: Some(parent.into()),
        name: None,
        description: None,
    }
}

fn code(error: anyhow::Error) -> &'static str {
    error.downcast::<DirectoryError>().unwrap().code()
}

#[derive(Default)]
struct Notifications {
    directories: AtomicUsize,
    content: AtomicUsize,
}

impl DirectoryMutationNotifier for Notifications {
    fn directory_mutated(&self) {
        self.directories.fetch_add(1, Ordering::Relaxed);
    }
}
impl NoteMutationNotifier for Notifications {
    fn note_mutated(&self) {
        self.content.fetch_add(1, Ordering::Relaxed);
    }
}

async fn contracts(ctx: &Context, storage: Arc<dyn StorageBackend>, target: &Context) {
    let notifications = Arc::new(Notifications::default());
    let ctx = &ctx
        .clone()
        .with_directory_mutation_notifier(notifications.clone())
        .with_note_mutation_notifier(notifications.clone());
    let top = directory(ctx, None, "研究").await;
    let child = directory(ctx, Some(&top.id), "Samples").await;
    let empty = directory(ctx, Some(&child.id), "Empty").await;

    let (a, b) = tokio::join!(
        create_directory(
            ctx,
            CreateDirectoryInput {
                parent_id: None,
                name: "Café".into(),
                description: None
            }
        ),
        create_directory(
            ctx,
            CreateDirectoryInput {
                parent_id: None,
                name: " Cafe\u{301} ".into(),
                description: None
            }
        ),
    );
    let normalized = match (a, b) {
        (Ok(winner), Err(error)) | (Err(error), Ok(winner)) => {
            assert_eq!(code(error), "directory_name_conflict");
            winner
        }
        other => panic!("exactly one normalized name may win: {other:?}"),
    };
    assert_eq!(normalized.name, "Café");
    let other = directory(ctx, None, "Other").await;
    let (a, b) = tokio::join!(
        patch_directory(ctx, &normalized.id, parent_patch(&other.id)),
        patch_directory(ctx, &other.id, parent_patch(&normalized.id)),
    );
    assert!(
        matches!((a, b), (Ok(_), Err(error)) | (Err(error), Ok(_)) if error.downcast_ref::<DirectoryError>().is_some_and(|error| error.code() == "directory_cycle"))
    );

    let root_note = save_note_in_directory(
        ctx,
        note_input("Quartz quartz quartz", "mineral"),
        Some(ROOT_DIRECTORY_ID.into()),
    )
    .await
    .unwrap();
    assert_eq!(root_note.location, NoteLocation::default());
    let restricted =
        save_note_in_directory(ctx, note_input("Quartz", "mineral"), Some(child.id.clone()))
            .await
            .unwrap();
    let different_label = save_note_in_directory(
        ctx,
        note_input("Quartz quartz", "other"),
        Some(child.id.clone()),
    )
    .await
    .unwrap();
    assert_eq!(restricted.location.placement_revision, 1);
    let invalid_id = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        code(
            save_note_in_directory(
                ctx,
                note_input("Missing target", "failure"),
                Some(invalid_id.clone())
            )
            .await
            .unwrap_err()
        ),
        "directory_not_found"
    );
    let lookup = DirectoryScope::Directory {
        id: top.id.clone(),
        recursive: true,
    };
    let labels = Some("kind=mineral".to_owned());
    let items = list_located_note_summaries(
        ctx,
        ListNotesParams {
            limit: Some(1),
            offset: None,
            label: labels.clone(),
        },
        lookup.clone(),
    )
    .await
    .unwrap();
    assert_eq!(
        items.iter().map(|item| &item.note.id).collect::<Vec<_>>(),
        vec![&restricted.note.id]
    );
    assert_eq!(
        count_notes_scoped(ctx, labels.clone(), lookup.clone())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        count_notes_scoped(
            ctx,
            None,
            DirectoryScope::Directory {
                id: top.id.clone(),
                recursive: false
            }
        )
        .await
        .unwrap(),
        0
    );
    assert_eq!(
        count_notes_scoped(
            ctx,
            None,
            DirectoryScope::Directory {
                id: ROOT_DIRECTORY_ID.into(),
                recursive: true
            }
        )
        .await
        .unwrap(),
        3
    );
    assert_eq!(
        count_notes_scoped(ctx, None, DirectoryScope::Unfiled)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        get_directory(ctx, ROOT_DIRECTORY_ID, DirectoryOverviewOptions::default())
            .await
            .unwrap()
            .active_note_count,
        1
    );
    drain_embedding_jobs(ctx, 20).await.unwrap();
    let found = search_notes_scoped(ctx, "Quartz", 1, labels, lookup)
        .await
        .unwrap();
    assert_eq!(found[0].note.note.id, restricted.note.id);
    assert_eq!(found[0].location, restricted.location);
    assert_eq!(
        code(
            search_notes_scoped(
                ctx,
                "",
                0,
                None,
                DirectoryScope::Directory {
                    id: invalid_id,
                    recursive: false
                }
            )
            .await
            .unwrap_err()
        ),
        "directory_not_found"
    );

    let before_jobs = storage
        .session()
        .await
        .unwrap()
        .embedding_dashboard_status()
        .await
        .unwrap();
    let before_directory_events = notifications.directories.load(Ordering::Relaxed);
    let (a, b) = tokio::join!(
        move_notes(ctx, &child.id, vec![entry(&root_note.note.id, 0)]),
        move_notes(ctx, &other.id, vec![entry(&root_note.note.id, 0)]),
    );
    let first_move = match (a, b) {
        (Ok(winner), Err(error)) | (Err(error), Ok(winner)) => {
            assert_eq!(code(error), "stale_placement_revision");
            winner.into_iter().next().unwrap()
        }
        other => panic!("only one move may win: {other:?}"),
    };
    assert_eq!(first_move.location.placement_revision, 1);
    let unchanged = move_notes(
        ctx,
        &first_move.location.directory_id,
        vec![entry(&root_note.note.id, 1)],
    )
    .await
    .unwrap();
    assert_eq!(unchanged[0].location, first_move.location);
    assert_eq!(
        notifications.directories.load(Ordering::Relaxed),
        before_directory_events + 1
    );
    assert_eq!(notifications.content.load(Ordering::Relaxed), 0);
    assert_eq!(
        before_jobs,
        storage
            .session()
            .await
            .unwrap()
            .embedding_dashboard_status()
            .await
            .unwrap()
    );

    let rollback = move_notes(
        ctx,
        &top.id,
        vec![
            entry(&different_label.note.id, 1),
            entry(&root_note.note.id, 0),
        ],
    )
    .await
    .unwrap_err();
    assert_eq!(code(rollback), "stale_placement_revision");
    assert_eq!(
        get_located_note(ctx, &different_label.note.id)
            .await
            .unwrap()
            .unwrap()
            .0
            .location,
        different_label.location
    );
    let after_move = move_notes(ctx, ROOT_DIRECTORY_ID, vec![entry(&root_note.note.id, 1)])
        .await
        .unwrap();
    assert_eq!(after_move[0].location.placement_revision, 2);
    assert_eq!(
        code(
            move_notes(ctx, &child.id, vec![entry(&root_note.note.id, 0)])
                .await
                .unwrap_err()
        ),
        "stale_placement_revision"
    );
    let (located, _) = get_located_note(ctx, &root_note.note.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(located.note, root_note.note);

    let edit = replace_note(
        ctx,
        &restricted.note.id,
        1,
        note_input("Quartz updated", "mineral"),
    );
    let archive = move_notes(ctx, &empty.id, vec![entry(&restricted.note.id, 1)]);
    let (edit, archive) = tokio::join!(edit, archive);
    let edited = edit.unwrap();
    let placement = archive.unwrap().remove(0).location;
    let (located, breadcrumbs) = get_located_note(ctx, &restricted.note.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(located.location, placement);
    assert_eq!(located.note.revision, edited.revision);
    assert_eq!(breadcrumbs.last().unwrap().id, empty.id);
    delete_note(ctx, &restricted.note.id, edited.revision)
        .await
        .unwrap();
    assert_eq!(
        code(delete_directory(ctx, &empty.id, 1).await.unwrap_err()),
        "directory_not_empty"
    );
    let trash = list_located_deleted_note_summaries_scoped(
        ctx,
        DirectoryScope::Directory {
            id: empty.id.clone(),
            recursive: false,
        },
    )
    .await
    .unwrap();
    assert_eq!(trash[0].location, placement);
    let trash_revision = trash[0].note.revision;
    restore_notes(
        ctx,
        &[RestoreNoteInput {
            id: restricted.note.id.clone(),
            expected_revision: trash_revision,
        }],
    )
    .await
    .unwrap();
    let restored = get_located_note(ctx, &restricted.note.id)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(restored.location, placement);
    delete_note(ctx, &restricted.note.id, restored.note.revision)
        .await
        .unwrap();
    let trashed_move = move_notes(
        ctx,
        &child.id,
        vec![entry(&restricted.note.id, placement.placement_revision)],
    )
    .await
    .unwrap();
    assert_eq!(trashed_move[0].location.directory_id, child.id);

    let json = export_json(ctx).await.unwrap();
    let restored_stats = import_json(target, &json).await.unwrap();
    assert_eq!(restored_stats.notes_added, 3);
    assert_eq!(restored_stats.directories_added, 5);
    assert_eq!(restored_stats.placements_added, 3);
    let imported_trash = list_located_deleted_note_summaries(target).await.unwrap();
    assert_eq!(imported_trash[0].location.directory_id, child.id);
    assert_eq!(imported_trash[0].location.placement_revision, 1);
    let imported_root = get_located_note(target, &root_note.note.id)
        .await
        .unwrap()
        .unwrap()
        .0;
    assert_eq!(imported_root.location.directory_id, ROOT_DIRECTORY_ID);
    assert_eq!(imported_root.location.placement_revision, 1);
    assert_eq!(
        get_directory(target, &empty.id, DirectoryOverviewOptions::default())
            .await
            .unwrap()
            .directory
            .description,
        "**Empty**"
    );
    move_notes(target, &child.id, vec![entry(&root_note.note.id, 1)])
        .await
        .unwrap();
    let second = import_json(target, &json).await.unwrap();
    assert_eq!(
        (
            second.notes_skipped,
            second.directories_reused,
            second.placements_added
        ),
        (3, 5, 0)
    );
    assert_eq!(
        get_located_note(target, &root_note.note.id)
            .await
            .unwrap()
            .unwrap()
            .0
            .location
            .directory_id,
        child.id
    );

    let mut conflicting: serde_json::Value = serde_json::from_str(&json).unwrap();
    conflicting["directories"][0]["description"] = "conflict".into();
    let extra = uuid::Uuid::new_v4().to_string();
    conflicting["notes"].as_array_mut().unwrap().push(serde_json::json!({
        "id": extra, "title":"Must not import","content":"atomic", "created_at":1, "updated_at":1, "labels":[]
    }));
    assert!(import_json(target, &conflicting.to_string())
        .await
        .unwrap_err()
        .to_string()
        .contains("conflicts"));
    assert!(get_note(target, &extra).await.unwrap().is_none());
    conflicting["note_placements"][0]["directory_id"] = uuid::Uuid::new_v4().to_string().into();
    assert!(import_json(target, &conflicting.to_string())
        .await
        .unwrap_err()
        .to_string()
        .contains("missing directory"));

    let deleted = storage
        .session()
        .await
        .unwrap()
        .get_sync_note(&restricted.note.id)
        .await
        .unwrap()
        .unwrap();
    permanently_delete_note(ctx, &restricted.note.id, deleted.revision)
        .await
        .unwrap();
    assert!(storage
        .session()
        .await
        .unwrap()
        .note_locations(&[restricted.note.id])
        .await
        .unwrap()
        .is_empty());
    delete_directory(ctx, &empty.id, 1).await.unwrap();

    let contested = directory(ctx, None, "Contested").await;
    let (removed, moved) = tokio::join!(
        delete_directory(ctx, &contested.id, 1),
        move_notes(ctx, &contested.id, vec![entry(&root_note.note.id, 2)]),
    );
    match (removed, moved) {
        (Ok(()), Err(error)) => assert_eq!(code(error), "directory_not_found"),
        (Err(error), Ok(moved)) => {
            assert_eq!(code(error), "directory_not_empty");
            assert_eq!(moved[0].location.directory_id, contested.id);
        }
        result => panic!("delete and move must serialize: {result:?}"),
    };

    drain_embedding_jobs(ctx, 20).await.unwrap();
    let pending = save_note(ctx, note_input("In-flight embedding", "test"))
        .await
        .unwrap();
    let pauses = Arc::new(PausedEmbedder::default());
    let files = tempfile::tempdir().unwrap();
    let worker = Context::new(
        storage.clone(),
        pauses.clone(),
        Arc::new(::note_attachments::FilesystemAttachmentStore::new(
            files.path().join("objects"),
        )),
    );
    let archive_while_embedding = async {
        tokio::time::timeout(std::time::Duration::from_secs(5), pauses.started.notified())
            .await
            .unwrap();
        let before = embedding_dashboard_status(ctx).await.unwrap();
        assert_eq!(before.processing_note.as_ref().unwrap().id, pending.id);
        move_notes(ctx, &top.id, vec![entry(&pending.id, 0)])
            .await
            .unwrap();
        assert_eq!(embedding_dashboard_status(ctx).await.unwrap(), before);
        pauses.resume.notify_one();
    };
    let (job, ()) = tokio::join!(process_next_embedding_job(&worker), archive_while_embedding);
    let job = job.unwrap().unwrap();
    assert_eq!(job.note_id, pending.id);
    assert_eq!(job.status, ProcessEmbeddingJobStatus::Completed);
    assert!(process_next_embedding_job(ctx).await.unwrap().is_none());
}

#[derive(Default)]
struct PausedEmbedder {
    started: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl note_embedding::Embedder for PausedEmbedder {
    async fn embed(&self, text: &str) -> anyhow::Result<note_embedding::DenseVector> {
        self.started.notify_one();
        self.resume.notified().await;
        note_embedding::StubEmbedder.embed(text).await
    }
}

#[tokio::test]
async fn turso_virtual_directory_contracts() {
    let (ctx, storage, _dir) = support::test_context().await;
    let (target, _, _target_dir) = support::test_context().await;
    contracts(&ctx, storage.clone(), &target).await;
}

#[tokio::test]
async fn postgres_virtual_directory_contracts() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipping postgres_virtual_directory_contracts: TEST_DATABASE_URL is unset");
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let (db, ctx, storage, _dir) = postgres_context(&admin, &url).await;
    let (target_db, target, target_storage, _target_dir) = postgres_context(&admin, &url).await;
    contracts(&ctx, storage.clone(), &target).await;
    drop(ctx);
    drop(target);
    storage.close().await;
    target_storage.close().await;
    for db in [db, target_db] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE {db}")))
            .execute(&admin)
            .await
            .unwrap();
    }
}

async fn postgres_context(
    admin: &sqlx::PgPool,
    url: &str,
) -> (
    String,
    Context,
    Arc<note_storage_pg::PgStorage>,
    tempfile::TempDir,
) {
    let db = format!("directories_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {db}")))
        .execute(admin)
        .await
        .unwrap();
    let mut isolated_url = url::Url::parse(url).unwrap();
    isolated_url.set_path(&format!("/{db}"));
    let setup = sqlx::PgPool::connect(isolated_url.as_str()).await.unwrap();
    sqlx::query("CREATE EXTENSION vector")
        .execute(&setup)
        .await
        .unwrap();
    setup.close().await;
    let storage = Arc::new(
        note_storage_pg::PgStorage::connect(isolated_url.as_str(), 5)
            .await
            .unwrap(),
    );
    let dir = tempfile::tempdir().unwrap();
    let ctx = Context::new(
        storage.clone(),
        Arc::new(note_embedding::StubEmbedder),
        Arc::new(::note_attachments::FilesystemAttachmentStore::new(
            dir.path().join("attachments"),
        )),
    );
    (db, ctx, storage, dir)
}
