//! Merging a change into the folders of a commit.
//!
//! A change is compared as a whole: the folder that it began with, the one that it ends with, and
//! the one that there is now. What comes out depends on these three and on which files were moved
//! or deleted, and on nothing else that is stored.

mod check;
mod content;
mod error;
mod folders;
mod links;
mod merge;
mod step;
mod text;
mod whole;

pub use avcs_objects::tree::LONGEST_TARGET;
pub use check::{Checked, Commit};
pub use content::{BuiltBlob, MOST_CONTENT, build_blob};
pub use error::{Fault, LandError};
pub use folders::{File, Folders, MOST_DEPTH, MOST_FILES, MOST_LINKS, MOST_PATH_BYTES, Records};
pub use links::MOST_LINK_NAMES;
pub use merge::{Batch, Change, Conflict, ConflictKind, Outcome, Removed, Returned};
pub use step::Step;
pub use text::{MOST_LINES, MOST_TEXT_BYTES, Region};
pub use whole::MOST_MERGED_FOLDERS;

/// The rules by which changes are merged. Whatever changes a result, down to how lines are compared
/// and in what blob a merged file is, needs another one, and what was merged by these stays as it
/// is.
pub const MERGE_VERSION: &str = "change3/1";
