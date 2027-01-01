//! The rules of an AVCS repository, on top of its store: which operations a view holds, and
//! whose evidence, decisions and changes count, and which state becomes a protected head.
//!
//! It neither speaks HTTP nor prints, so that a server and a command line tool give the same
//! answers by calling the same functions. The reference is `src/api/repo.ts`;
//! `test/cross/repo.test.ts` compares the two.

#[cfg(test)]
extern crate self as avcs_repo;

mod blame;
mod blame_lines;
mod capture;
mod conversation;
mod error;
mod file;
mod finalize;
mod gc;
mod govern;
mod head;
mod integrate;
mod lease;
mod line;
mod lines;
mod members;
mod memo;
mod read;
mod release;
mod shared;
mod trust;
mod undo;
mod view;
mod worktree;
mod write;

pub use avcs_store::Listed;
pub use blame::{Blame, blame, history_of};
pub use blame_lines::{BlamedLine, blame_lines, blame_lines_until, entity_history, text_lines};
pub use capture::{Capture, CaptureError, Captured, evicted};
pub use conversation::{Conversation, ConversationSource};
pub use error::{Absent, RepoError, SettledShare, Share};
pub use file::{FileLimits, checkpoint_file, checkpoint_file_until};
pub use finalize::{
    Early, FileChange, Files, Finalize, Leaving, Named, Refusal, Verdict, finalize,
    finalize_message, finalize_until, leaving, leaving_until, proposal,
};
pub use gc::{Unused, remove_unused};
pub use govern::{
    Eviction, Finished, Rules, count_evicted, finish_redactions, pieces, rules_of, set_aside,
};
pub use integrate::{
    Contention, Contestant, Integrate, Integrated, Ruling, integrate, integrate_message,
    integrate_until, ticket_of,
};
pub use lease::{
    Concern, LeaseConflict, LeaseHolder, Rival, Warning, active_leases, contention, scopes_overlap,
};
pub use read::{active_policy, get_view, landed_workspaces, workspace_names};
pub use release::{Released, files_of};
pub use shared::{
    Instead, Linked, SharedMode, SharedPath, drop_cache, remove_unused_caches, share, shared_paths,
    unshare,
};
pub use trust::{Trust, missing_role};
pub use undo::{Evicting, Undoing, Undone};
pub use view::{
    Fold, FoldOptions, Missing, SetAside, Unknown, Unmerged, fold_at, fold_checkpoint, fold_view,
    fold_view_until,
};
pub use worktree::{CheckoutError, Written, check_out, export, file_content, project};
pub use write::{Signer, WriteError, Writer, iso, oid_of_content};
