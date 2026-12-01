#[cfg(test)]
extern crate self as note_pipelines;

pub mod context;
pub use context::*;

pub mod bulk_update_note_labels;
pub use bulk_update_note_labels::*;

mod batch_note_targets;
pub use batch_note_targets::*;

pub mod batch_update_note_labels;
pub use batch_update_note_labels::*;

pub mod batch_delete_notes;
pub use batch_delete_notes::*;

pub mod org;

pub mod mutation_error;
pub use mutation_error::*;

pub mod note_attachments;
pub use note_attachments::*;

mod generated_attachments;

pub mod chunk;
pub use chunk::*;

pub mod embedding_queue;
pub use embedding_queue::*;

pub mod label_keys;
pub use label_keys::*;

pub mod get_note;
pub use get_note::*;

pub mod list_notes;
pub use list_notes::*;

pub mod save_note;
pub use save_note::*;

pub mod search_notes;
pub use search_notes::*;

pub mod update_note;
pub use update_note::*;

pub mod replace_patch_note;
pub use replace_patch_note::*;

pub mod edit_note;
pub use edit_note::*;

pub mod export;
pub use export::*;

pub mod note_export;
pub use note_export::*;

pub mod system;
pub use system::*;

pub mod sync;

mod directories;
mod directory_backup;
pub use directories::*;
