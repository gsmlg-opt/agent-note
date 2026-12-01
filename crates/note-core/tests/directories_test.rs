use note_core::{
    normalize_directory_name, Directory, DirectoryTree, DirectoryTreeError, ROOT_DIRECTORY_ID,
};

fn directory(id: &str, parent_id: Option<&str>, name: &str) -> Directory {
    Directory {
        id: id.into(),
        parent_id: parent_id.map(str::to_owned),
        name: name.into(),
        description: String::new(),
        revision: 1,
        created_at: 0,
        updated_at: 0,
    }
}

#[test]
fn directory_names_are_trimmed_normalized_and_validated() {
    assert_eq!(
        normalize_directory_name("  e\u{301} 文档  ").unwrap(),
        "é 文档"
    );
    for invalid in ["", " . ", "..", "a/b", "a\\b", "a\0b"] {
        assert!(normalize_directory_name(invalid).is_err(), "{invalid:?}");
    }
    assert!(normalize_directory_name(&"文".repeat(129)).is_err());
}

#[test]
fn moving_checks_cycles_and_the_height_of_the_entire_subtree() {
    let mut directories = vec![
        directory(ROOT_DIRECTORY_ID, None, "Unfiled"),
        directory("src", Some(ROOT_DIRECTORY_ID), "Source"),
        directory("child", Some("src"), "Child"),
    ];
    let mut parent = ROOT_DIRECTORY_ID.to_owned();
    for depth in 1..=63 {
        let id = format!("d{depth}");
        directories.push(directory(&id, Some(&parent), &id));
        parent = id;
    }
    let tree = DirectoryTree::new(directories).unwrap();
    assert_eq!(
        tree.validate_position(Some("src"), "child", "Source"),
        Err(DirectoryTreeError::Cycle)
    );
    assert_eq!(
        tree.validate_position(Some("src"), "d63", "Source"),
        Err(DirectoryTreeError::Depth)
    );
    assert_eq!(tree.validate_position(Some("src"), "d62", "Source"), Ok(()));
}

#[test]
fn tree_rejects_disconnected_parent_cycles() {
    let tree = DirectoryTree::new(vec![
        directory(ROOT_DIRECTORY_ID, None, "Unfiled"),
        directory("a", Some("b"), "A"),
        directory("b", Some("a"), "B"),
    ]);
    assert_eq!(tree.unwrap_err(), DirectoryTreeError::Cycle);
}
