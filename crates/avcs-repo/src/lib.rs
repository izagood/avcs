//! The rules of an AVCS repository, on top of its store: which operations a view holds, and
//! whose evidence, decisions and changes count.
//!
//! It neither speaks HTTP nor prints, so that a server and a command line tool give the same
//! answers by calling the same functions. The reference is `src/api/repo.ts`;
//! `test/cross/repo.test.ts` compares the two.

mod error;
mod read;
mod trust;
mod view;

pub use error::RepoError;
pub use read::{Listed, active_policy, get_view, landed_workspaces};
pub use trust::Trust;
pub use view::{Fold, FoldOptions, Missing, fold_view};
