use note_core::{Directory, NoteLocation, ROOT_DIRECTORY_ID};
use note_storage::{
    NewNote, NoteMutationResult, StorageBackend, StorageErrorKind, TransactionMode,
};

const DIRECTORY_ID: &str = "a0000000-0000-4000-8000-000000000001";
const DUPLICATE_ID: &str = "a0000000-0000-4000-8000-000000000002";
const NOTE_ID: &str = "a0000000-0000-4000-8000-000000000003";
const IMPLICIT_NOTE_ID: &str = "a0000000-0000-4000-8000-000000000004";

pub async fn run_virtual_directories_contract(storage: &dyn StorageBackend) {
    let root = ROOT_DIRECTORY_ID.to_owned();
    let directory = Directory {
        id: DIRECTORY_ID.into(),
        parent_id: Some(root.clone()),
        name: "项目 É".into(),
        description: "**Description**".into(),
        revision: 1,
        created_at: 10,
        updated_at: 10,
    };
    let ids = [NOTE_ID.to_owned(), IMPLICIT_NOTE_ID.to_owned()];
    let in_directory = NoteLocation {
        directory_id: DIRECTORY_ID.into(),
        placement_revision: 1,
        placement_updated_at: Some(20),
    };
    let in_root = NoteLocation {
        directory_id: root.clone(),
        placement_revision: 2,
        placement_updated_at: Some(30),
    };
    let note = |id, created_at| NewNote {
        id,
        title: "Document",
        content: "Markdown content",
        attachments: &[],
        created_at,
        updated_at: 12,
        note_revision: 1,
        deleted_at: None,
    };

    let session = storage.session().await.unwrap();
    let directories = session.all_directories().await.unwrap();
    assert_eq!(directories.len(), 1);
    assert_eq!(directories[0].id, root);
    assert!(directories[0].parent_id.is_none());
    assert_eq!(
        session
            .insert_directory(&directory)
            .await
            .unwrap_err()
            .kind(),
        StorageErrorKind::Transaction
    );
    drop(session);

    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    tx.insert_directory(&directory).await.unwrap();
    tx.insert_note(note(NOTE_ID, 12)).await.unwrap();
    tx.insert_note(note(IMPLICIT_NOTE_ID, 11)).await.unwrap();
    assert_eq!(tx.directory_note_counts(&root).await.unwrap(), (2, 0));
    assert!(tx.note_locations(&ids).await.unwrap().is_empty());
    assert!(tx
        .set_note_location(NOTE_ID, &in_directory, 0)
        .await
        .unwrap());
    assert!(!tx
        .set_note_location(NOTE_ID, &in_directory, 0)
        .await
        .unwrap());
    assert_eq!(
        tx.directory_note_ids(&[root.clone()]).await.unwrap(),
        [IMPLICIT_NOTE_ID]
    );
    assert_eq!(
        tx.directory_note_ids(&[directory.id.clone()])
            .await
            .unwrap(),
        [NOTE_ID]
    );
    assert_eq!(
        tx.note_summaries_by_ids(&ids, Some(1), Some(1))
            .await
            .unwrap()[0]
            .id,
        IMPLICIT_NOTE_ID
    );
    let unchanged = tx.get_note(NOTE_ID).await.unwrap().unwrap();
    assert_eq!((unchanged.revision, unchanged.updated_at), (1, 12));
    tx.commit().await.unwrap();

    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    let duplicate = Directory {
        id: DUPLICATE_ID.into(),
        ..directory.clone()
    };
    assert_eq!(
        tx.insert_directory(&duplicate).await.unwrap_err().kind(),
        StorageErrorKind::Constraint
    );
    tx.rollback().await.unwrap();

    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    let distinct = Directory {
        name: "项目 é".into(),
        ..duplicate
    };
    tx.insert_directory(&distinct).await.unwrap();
    let renamed = Directory {
        name: "Archived".into(),
        revision: 2,
        updated_at: 21,
        ..directory.clone()
    };
    assert!(tx.update_directory(&renamed, 1).await.unwrap());
    assert!(!tx.update_directory(&renamed, 1).await.unwrap());
    assert!(matches!(
        tx.soft_delete_note(NOTE_ID, 1, 25).await.unwrap(),
        NoteMutationResult::Applied { revision: 2, .. }
    ));
    assert_eq!(
        tx.directory_note_counts(DIRECTORY_ID).await.unwrap(),
        (0, 1)
    );
    assert!(tx
        .directory_note_ids(&[directory.id.clone()])
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        tx.note_locations(&ids).await.unwrap()[NOTE_ID],
        in_directory
    );
    tx.commit().await.unwrap();

    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    assert_eq!(
        tx.delete_directory(DIRECTORY_ID, 2)
            .await
            .unwrap_err()
            .kind(),
        StorageErrorKind::Constraint
    );
    tx.rollback().await.unwrap();

    let snapshot = storage.begin(TransactionMode::Snapshot).await.unwrap();
    assert_eq!(
        snapshot.directory_note_counts(DIRECTORY_ID).await.unwrap(),
        (0, 1)
    );
    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    assert!(matches!(
        tx.restore_note(NOTE_ID, 2).await.unwrap(),
        NoteMutationResult::Applied { revision: 3, .. }
    ));
    assert_eq!(
        tx.note_locations(&ids).await.unwrap()[NOTE_ID],
        in_directory
    );
    assert!(tx.set_note_location(NOTE_ID, &in_root, 1).await.unwrap());
    assert!(!tx
        .set_note_location(NOTE_ID, &in_directory, 0)
        .await
        .unwrap());
    assert_eq!(tx.directory_note_ids(&[root.clone()]).await.unwrap(), ids);
    assert_eq!(tx.note_locations(&ids).await.unwrap()[NOTE_ID], in_root);
    assert!(tx.delete_directory(DIRECTORY_ID, 2).await.unwrap());
    tx.commit().await.unwrap();
    assert_eq!(
        snapshot.directory_note_counts(DIRECTORY_ID).await.unwrap(),
        (0, 1)
    );
    assert_eq!(
        snapshot.note_locations(&ids).await.unwrap()[NOTE_ID],
        in_directory
    );
    snapshot.commit().await.unwrap();

    let tx = storage.begin(TransactionMode::Immediate).await.unwrap();
    tx.put_sync_note(note(NOTE_ID, 12)).await.unwrap();
    assert_eq!(tx.note_locations(&ids).await.unwrap()[NOTE_ID], in_root);
    tx.purge_sync_note(NOTE_ID).await.unwrap();
    assert!(tx.note_locations(&ids).await.unwrap().is_empty());
    assert_eq!(
        tx.directory_note_ids(&[root]).await.unwrap(),
        [IMPLICIT_NOTE_ID]
    );
    assert!(tx
        .all_directories()
        .await
        .unwrap()
        .iter()
        .any(|row| row.id == distinct.id));
    tx.commit().await.unwrap();
}
