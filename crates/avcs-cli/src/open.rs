//! Opening a store.

use std::path::Path;
use std::time::Duration;

use avcs_hub::apply_due;
use avcs_store::membership::Admins;
use avcs_store::{FsckReport, ObjectStore, StoreError, Unverified, is_repo};

use crate::Output;
use crate::error::CliError;
use crate::roots::Roots;

/// How old a temporary file must be before it is taken for one that a killed process left.
pub const LEFT_BEHIND: Duration = Duration::from_secs(60 * 60);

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
/// may be writing to it.
///
/// This writes to the store: it completes the logs, chooses the better copies and removes what
/// killed processes left. It does so even if something is damaged, and then returns an error, which
/// says in `outcome` what became of the command. Nothing else may be stored after that.
pub fn settle(
    store: &ObjectStore,
    outcome: &str,
    output: &mut Output,
) -> Result<FsckReport, CliError> {
    let _ = store.remove_leftovers(LEFT_BEHIND)?;
    let comparison = store.compare_copies()?;
    let report = store.fsck(true)?;
    let bad = report.corrupt.len() + report.lost.count.max(comparison.lost.count);
    if bad > 0 {
        return Err(CliError::told(format!(
            "{bad} object(s) in this store are damaged or may have lost their signature — {outcome}. \
             Before that, \
             the logs were completed, better copies chosen and left-over files removed where \
             needed. Run `avcs fsck` to see which objects, and get them from a peer again"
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

/// [`settle`], and tell about revocations that no root key confirms. The command goes on, but it has
/// failed.
pub fn settle_and_tell(
    store: &ObjectStore,
    outcome: &str,
    output: &mut Output,
) -> Result<(), CliError> {
    let report = settle(store, outcome, output)?;
    let (revocations, or_more) = revocations(&report);
    if !revocations.is_empty() {
        output.note(format!(
            "{}{or_more} revocation(s) here are not confirmed by a trusted root key, and the keys \
             they name may still be in use — run `avcs fsck`",
            revocations.len()
        ));
        output.failed = true;
    }
    Ok(())
}

/// The store at `dir`, in the order that writing needs. `outcome` as for [`settle`].
pub fn open_to_write(
    dir: &Path,
    outcome: &str,
    output: &mut Output,
) -> Result<ObjectStore, CliError> {
    let store = open(dir)?;
    settle_and_tell(&store, outcome, output)?;
    apply_due(&store)?;
    Ok(store)
}

/// The revocations that no root key confirms, and what to say after their number if there may be
/// more than are listed.
fn revocations(report: &FsckReport) -> (Vec<&Unverified>, &'static str) {
    let all = &report.unverified;
    // They come first in the list, which may be cut short.
    let found: Vec<&Unverified> = all.first.iter().filter(|u| u.revocation).collect();
    let cut = all.count > all.first.len() && found.len() == all.first.len();
    (found, if cut { " or more" } else { "" })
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

/// Tell about redactions that no admin signed. They are not applied, so what they evicted is taken
/// again when a peer sends it.
pub fn tell_redactions(store: &ObjectStore, output: &mut Output) -> Result<(), CliError> {
    if !store.has_roots() {
        return Ok(());
    }
    let oids = store.list_oids(Some("redaction"))?;
    if oids.is_empty() {
        return Ok(());
    }
    let admins = Admins::load(store)?;
    let mut without = 0;
    for oid in oids {
        // One that cannot be read counts, too: nobody can tell that an admin signed it.
        let signed = match store.get(&oid) {
            Ok(r) => admins.signed(r.str_field("by").unwrap_or_default(), "redaction", &r),
            Err(StoreError::Corrupt { .. }) => false,
            Err(e) => return Err(e.into()),
        };
        without += usize::from(!signed);
    }
    if without > 0 {
        output.note(format!(
            "{without} redaction(s) here are not signed by an admin, so they do not count, and what \
             they removed can come back from a peer — an admin has to redact the same content again"
        ));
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
    let (revocations, or_more) = revocations(report);
    if !revocations.is_empty() {
        output.part(format!(
            "✗ {}{or_more} revocation(s) that no trusted root key confirms — the keys they name may still be in use:",
            revocations.len()
        ));
        for u in &revocations {
            output.say(format!("   {}  — {}", u.oid, why(u)));
        }
        output.failed = true;
    }
    let others = all.count - revocations.len();
    if others > 0 && or_more.is_empty() {
        output.part(format!(
            "ℹ {others} membership(s) without effect: no trusted root key confirms them, or the key they name cannot be used"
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
