//! The rules of an AVCS repository, on top of its store: which operations a view holds, and
//! whose evidence, decisions and changes count, and which state becomes a protected head.
//!
//! It neither speaks HTTP nor prints, so that a server and a command line tool give the same
//! answers by calling the same functions. The reference is `src/api/repo.ts`;
//! `test/cross/repo.test.ts` compares the two.

#[cfg(test)]
extern crate self as avcs_repo;

mod capture;
mod error;
mod file;
mod finalize;
mod head;
mod integrate;
mod lease;
mod line;
mod lines;
mod members;
mod memo;
mod read;
mod trust;
mod view;
mod worktree;
mod write;

pub use avcs_store::Listed;
pub use capture::{Capture, CaptureError, Captured, evicted};
pub use error::{Absent, RepoError, SettledShare, Share};
pub use file::{FileLimits, checkpoint_file, checkpoint_file_until};
pub use finalize::{
    FileChange, Files, Finalize, Leaving, Named, Refusal, Verdict, finalize, finalize_message,
    finalize_until, leaving, leaving_until, proposal,
};
pub use integrate::{
    Contention, Contestant, Integrate, Integrated, Ruling, integrate, integrate_message,
    integrate_until, ticket_of,
};
pub use lease::{
    Concern, LeaseConflict, LeaseHolder, Rival, Warning, active_leases, contention, scopes_overlap,
};
pub use read::{active_policy, get_view, landed_workspaces};
pub use trust::{Trust, missing_role};
pub use view::{
    Fold, FoldOptions, Missing, SetAside, Unknown, Unmerged, fold_checkpoint, fold_view,
    fold_view_until,
};
pub use worktree::{CheckoutError, Written, check_out, export};
pub use write::{Signer, WriteError, Writer};
