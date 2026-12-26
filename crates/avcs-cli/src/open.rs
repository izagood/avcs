//! Opening a store.

use std::path::Path;
use std::time::Duration;

use avcs_store::{FsckReport, ObjectStore, Unverified, is_repo};

use crate::Output;
use crate::error::CliError;
use crate::roots::Roots;

/// How old a temporary file must be before it is taken for one that a killed process left.
const LEFT_BEHIND: Duration = Duration::from_secs(60 * 60);

/// The store at `dir`, with the root keys that this device trusts.
pub fn open(dir: &Path) -> Result<ObjectStore, CliError> {
    if !is_repo(dir) {
        return Err(CliError::NoRepo(dir.to_path_buf()));
    }
    let store = ObjectStore::new(dir);
    let roots = Roots::of(&store)?.list()?;
    Ok(store.with_roots(roots.into_iter().map(|r| r.0)))
}

/// Bring `store` into the order that storing, packing and judging who is an admin need. Others
/// may be writing to it. If something is damaged this is an error, and nothing may be stored.
pub fn settle(store: &ObjectStore, output: &mut Output) -> Result<FsckReport, CliError> {
    let _ = store.remove_leftovers(LEFT_BEHIND)?;
    let comparison = store.compare_copies()?;
    let report = store.fsck(true)?;
    let bad = report.corrupt.len() + report.lost.count.max(comparison.lost.count);
    if bad > 0 {
        return Err(CliError::told(format!(
            "{bad} object(s) in this store are damaged or may have lost their signature — nothing \
             was stored. Run `avcs fsck` to see which, and get them from a peer again"
        )));
    }
    if comparison.undecided.count > 0 {
        output.note(format!(
            "{} object(s) have several copies, and which one counts cannot be told without a root \
             key — add it with `avcs root add <key-file>`",
            comparison.undecided.count
        ));
    }
    Ok(report)
}

/// Say that nobody is an admin here, if there are members but no root key.
pub fn tell_no_root(store: &ObjectStore, output: &mut Output) -> Result<(), CliError> {
    if !store.has_roots() && !store.list_oids(Some("membership"))?.is_empty() {
        output.note(
            "this store has members, but this device trusts no root key for it, so nobody's role \
             can be confirmed — get the key from whoever runs the repo and add it with \
             `avcs root add <key-file>`",
        );
    }
    Ok(())
}

/// Tell about memberships that no root key confirms. A revocation among them is a failure, as the
/// key that it names may still be in use.
pub fn tell_unverified(report: &FsckReport, output: &mut Output) {
    let all = &report.unverified;
    if all.is_empty() {
        return;
    }
    // They come first in the list, which may be cut short.
    let revocations: Vec<&Unverified> = all.first.iter().filter(|u| u.revocation).collect();
    let cut = all.count > all.first.len() && revocations.len() == all.first.len();
    if !revocations.is_empty() {
        let or_more = if cut { " or more" } else { "" };
        output.say(format!(
            "\n✗ {}{or_more} revocation(s) that no trusted root key confirms — the keys they name may still be in use:",
            revocations.len()
        ));
        for u in &revocations {
            output.say(format!("   {}  — {}", u.oid, why(u)));
        }
        output.failed = true;
    }
    let others = all.count - revocations.len();
    if others > 0 && !cut {
        output.say(format!(
            "\nℹ {others} membership(s) without effect: no trusted root key confirms them, or the key they name cannot be used"
        ));
    }
    output.say("   get memberships from the hub again; what stays here has to be signed by a trusted root again");
}

fn why(u: &Unverified) -> &'static str {
    if u.endorsed {
        "a root signed it, but it names no key that can be used"
    } else if u.signed {
        "signed, but not by a trusted root"
    } else {
        "not signed"
    }
}
