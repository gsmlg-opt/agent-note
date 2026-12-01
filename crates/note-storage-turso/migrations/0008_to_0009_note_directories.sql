CREATE TABLE note_directories (
    id TEXT NOT NULL PRIMARY KEY,
    parent_id TEXT REFERENCES note_directories(id) ON DELETE RESTRICT,
    name TEXT COLLATE BINARY NOT NULL,
    name_key TEXT COLLATE BINARY NOT NULL,
    description TEXT NOT NULL,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    UNIQUE (parent_id, name_key),
    CHECK (name_key = name),
    CHECK ((parent_id IS NULL) = (id = '00000000-0000-0000-0000-000000000000')),
    CHECK (parent_id IS NOT NULL OR name = 'Unfiled')
);

INSERT INTO note_directories (id, parent_id, name, name_key, description, revision, created_at, updated_at)
VALUES ('00000000-0000-0000-0000-000000000000', NULL, 'Unfiled', 'Unfiled', '', 1, 0, 0);

CREATE TABLE note_placements (
    note_id TEXT NOT NULL PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    directory_id TEXT NOT NULL REFERENCES note_directories(id) ON DELETE RESTRICT,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    updated_at INTEGER NOT NULL
);

CREATE INDEX idx_note_placements_directory ON note_placements(directory_id, note_id);
