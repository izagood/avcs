//! Picking the operations of a view and reducing them.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

use avcs_core::Value;
use avcs_objects::{
    Actor, Checkpoint, Decision, Evidence, EvidenceResult, Intent, Line, Oids, Operation,
    OperationKind, OperationStatus, Policy, RoleName, ViewQuery,
};
use avcs_reducer::policy::compute_reliability_with;
use avcs_reducer::{
    Failed, FileConflict, Filter, Filtered, Limit, ReduceError, ReduceInput, Reduction,
    materialize_filtered, materialize_within,
};
use avcs_store::membership::Voucher;
use avcs_store::{ObjectStore, StoreError};

use crate::head;
use crate::lines::Edits;
use crate::read::{
    Contents, Reading, Source, active_policy, checkpoint, closure, deps, get_view, if_present,
    is_oid_of, is_unusable, landed, max_of, read, read_operation, read_typed, size_of_names,
};
use crate::trust::{Records, Said};
use crate::{Absent, Listed, RepoError, SettledShare, Share, Trust};

/// How to look at a view.
#[derive(Debug, Clone, Default)]
pub struct FoldOptions {
    /// Include the operations of this workspace although it has not landed.
    pub workspace: Option<String>,
    /// Project operations with these statuses instead of those the view names.
    pub include_statuses: Option<Vec<OperationStatus>>,
}

/// The state of a view.
#[derive(Debug, Clone)]
pub struct Fold {
    /// The tree, and how it came about. Operations that are held back because no member vouches
    /// for them are in `statuses` as `quarantined`.
    pub reduction: Reduction,
    /// Files with edits that overlap.
    pub file_conflicts: Vec<FileConflict>,
    /// Operations that are not in the tree although nothing speaks against them, because there would
    /// be too much to merge. They wait for a decision, but not between the sides of a conflict:
    /// once somebody builds on what is there instead, or there is less, they may fit. Tell the user.
    pub set_aside: Vec<SetAside>,
    /// The files that were not merged for the same reason and are shown as they were settled. There
    /// can be some although `set_aside` is empty. Tell the user.
    pub unmerged: Vec<Unmerged>,
    /// Operations left out for now because something has not arrived: an operation they were
    /// built on, or a content that they name or that one they were built on does. Also those that
    /// this version does not know, with what was built on them.
    pub pending: Vec<String>,
    /// The operations among `pending` that name a content that has not arrived. Those that are
    /// neither here nor in `unknown` wait for another operation. If one waits for an operation as well, its contents
    /// are not looked at until that has arrived.
    pub missing: Vec<Missing>,
    /// Operations of the protected head that somebody passed whose key was revoked since, if the
    /// files of the head are others without that. Somebody else has to pass them, or a reviewer
    /// has to decide about them, before another checkpoint can become the head. Tell the user.
    pub weakened: Listed<String>,
    /// Set if `weakened` could not be found out because it would have been too much, with those who
    /// signed most of what was read for it, as in [`RepoError::TooMuch`]. The files are the right
    /// ones all the same, but no other checkpoint can become the head. Tell the user.
    pub unchecked: Option<Vec<Share>>,
    /// The operations among `pending` that have a kind this version does not know. A newer one may
    /// give another tree, so tell the user.
    pub unknown: Vec<Unknown>,
    /// What the protected heads of other views were built on and is not here, cannot be read, or is
    /// not what it was stored as.
    /// Whether any of it belongs to this view cannot be told, so files may be missing. Tell the
    /// user.
    pub absent_elsewhere: Listed<Absent>,
    /// The operations among `pending` that are held back anyway, but name so many others that this
    /// was not kept. Whether what was built on them waits for something cannot be told.
    pub overlong: Listed<String>,
    /// Whether only members count. If not, there is neither a membership nor a root key, and
    /// everything was taken at its word. Whoever expects members has to check this: the root key
    /// may have been forgotten.
    pub governed: bool,
    /// Operations, evidence, decisions, promotions and intents that would count but do not have
    /// the form their type has. The operations among them are quarantined, and so is one that
    /// breaks the public API for an intent among them. The others are left out. An operation is
    /// also listed and quarantined if a content it names is malformed. Tell the user.
    pub malformed: Listed<String>,
    /// How many pieces of evidence and decisions do not count for lack of a signature.
    pub untrusted: usize,
    /// Memberships and revocations without effect. A revocation among them may still have to be
    /// signed by a root, so tell the user.
    pub unverified_memberships: Vec<String>,
    /// Edits that were accepted together.
    pub(crate) edits: Edits,
    /// The operations about each of `unmerged`.
    pub(crate) unmerged_ops: Vec<Vec<String>>,
}

/// An operation that waits for a content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// The operation.
    pub operation: String,
    /// The first blob that was looked for in vain: one that the operation names, or a part of it.
    /// Others may be missing too.
    pub blob: String,
}

/// An operation that is not in the tree although nothing speaks against it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAside {
    /// The operation. Its status is `needs_decision`.
    pub operation: String,
    /// The path that it names.
    pub file: String,
    /// Who answers for it: its author, or whoever promoted it if no member signed it. Of several
    /// names of one person only one.
    pub by: Vec<String>,
    /// What there would have been too much of.
    pub limit: Limit,
}

/// Files that were not merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unmerged {
    /// The path, or the first one of several that renames connect.
    pub file: String,
    /// What there would have been too much of.
    pub limit: Limit,
}

/// An operation of a kind that this version does not know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unknown {
    /// The operation.
    pub operation: String,
    /// Its kind.
    pub kind: String,
}

/// Reduce the view `name`.
///
/// - Evidence, decisions and promotions count if a member signed them that has the role for it:
///   proposer for evidence, reviewer for the others. See [`Trust`] for repositories without
///   members.
/// - Operations that no member with the role of proposer signed are quarantined, unless a
///   reviewer promoted them or they are part of a protected head. The latter keeps the files of
///   somebody whose key was revoked. As nobody has to have signed them, their content has to be
///   the one their oid stands for: otherwise this is [`RepoError::Mismatch`].
/// - A record of these types that is malformed, or that is stored in a form which is not read here
///   (see [`ObjectStore::unread`]), is left out and listed in [`Fold::malformed`], and so is an
///   operation that names a malformed content. An operation in such a form that was promoted or is
///   part of a protected head is an error. So is a policy, view, line or protected head that is
///   malformed, because leaving it out would loosen a rule or change the view.
/// - An operation that names a content that has not arrived is left out for now, together with
///   what was built on it; see [`Fold::missing`]. If it is part of a protected head this is
///   [`RepoError::Content`], so that a file that was settled does not disappear.
/// - An operation of a kind that this version does not know is left out in the same way; see
///   [`Fold::unknown`]. If it was promoted or is part of a protected head this is
///   [`ReduceError::UnknownKind`].
/// - Of evidence only what the reduction needs is kept, and counts as memory: what it says about
///   operations that are reduced here. If the records and the contents that operations name take
///   too much together all the same, the error names the keys that most of it is signed with:
///   [`RepoError::TooMuch`].
/// - For the same reason everything that the protected head of this view was built on has to be
///   here, and so has what any operation of this view was built on that is part of the protected
///   head of another one. If not, this is [`RepoError::Incomplete`]. Whatever else the heads of
///   other views were built on and is not here is listed in [`Fold::absent_elsewhere`].
/// - What the operations that are held back were built on counts by itself, not as memory of the
///   records. If it is too much, the longest lists are not kept: see [`Fold::overlong`].
/// - Evidence that somebody produced for their own operation says nothing, neither about it nor
///   about their standing. Members who share a key are the same person. For an operation that no
///   member signed, the same goes for whoever promoted it, except that a failure counts. Once it
///   is part of the protected head of this view, a pass also does, but only for the rules that
///   demand evidence, so that a file which was finalized stays when a key is revoked. It adds
///   nothing to a score or to anybody's standing, and has no say in which of overlapping lines
///   stay.
/// - Of contradictory decisions the one counts that was signed with the key of the higher role,
///   whatever other keys its author has.
/// - What somebody passed counts no more once their key is revoked, also for the protected head.
///   [`Fold::weakened`] lists the operations whose files are others for that. If there is too much
///   to look at for it, that is no error here: see [`Fold::unchecked`].
/// - Of the concurrent edits of one file only a few of each person count, but always those that are
///   part of the protected head. If merging files takes too much all the same, those that take the
///   most are shown as the head has them. What is left out for this is listed in
///   [`Fold::set_aside`] and [`Fold::unmerged`]. Only what the head itself takes can be too much for
///   there to be an answer: [`RepoError::TooMuchSettled`].
/// - Nothing is written, not even what the reference implementation fills in on the way.
///
/// A store that another implementation writes to has to be prepared first; see
/// [`ObjectStore::compare_copies`].
pub fn fold_view(
    store: &ObjectStore,
    name: &str,
    options: &FoldOptions,
) -> Result<Fold, RepoError> {
    fold_view_until(store, name, options, &|| false)
}

/// [`fold_view`], which gives up soon after `stop` returns true; [`RepoError::is_stopped`] tells
/// that this is why there is no answer.
///
/// `stop` can look at the time or at a flag that somebody sets. It is asked again and again, before
/// each object that is read and each piece of the reduction, so it has to be quick, and must not
/// change its mind. It is not asked while the members are checked and the objects are listed.
pub fn fold_view_until(
    store: &ObjectStore,
    name: &str,
    options: &FoldOptions,
    stop: &dyn Fn() -> bool,
) -> Result<Fold, RepoError> {
    let source = Source::until(store, stop);
    source.go_on()?;
    let trust = Trust::load(store)?;
    let scope = Scope {
        lenient: true,
        filter: FILTER,
        ..Scope::default()
    };
    let weakened = || -> Result<_, RepoError> {
        if !trust.has_revoked() {
            return Ok((Listed::default(), None));
        }
        let Some(oid) = store.get_ref(&format!("head:{name}"))? else {
            return Ok((Listed::default(), None));
        };
        let heads = checkpoint(source, &oid)?.head_ops;
        let head = closure(source, heads, false, &HashSet::new())?;
        match head::review(source, &trust, name, &head, None, true) {
            Ok(review) => Ok((review.weakened, None)),
            // Whoever signed too much must not be able to stop everybody else with it.
            Err(RepoError::TooMuch { shares, .. }) => Ok((Listed::default(), Some(shares))),
            Err(e) if e.limit().is_some() => Ok((Listed::default(), Some(Vec::new()))),
            Err(e) => Err(e),
        }
    };
    // First, so that the files of the view are not held all the while. What is wrong with the view
    // itself is still what is reported.
    let weakened = weakened();
    let mut fold = fold(source, &trust, name, options, scope)?;
    (fold.weakened, fold.unchecked) = weakened?;
    Ok(fold)
}

/// The state that the checkpoint `oid` was made of, with the name of its view, or that of `view` if
/// that is not known.
///
/// `None` if what is here now does not give the tree of the checkpoint: something has not arrived,
/// or was decided otherwise since. Then nobody should take other files for those.
pub fn fold_checkpoint(
    store: &ObjectStore,
    oid: &str,
    view: &str,
) -> Result<Option<(String, Fold)>, RepoError> {
    let (source, trust) = (Source::new(store), Trust::load(store)?);
    let made = checkpoint(source, oid)?;
    let own: Result<avcs_objects::View, _> = read_typed(source, &made.view_oid, "view");
    let name = own.map_or_else(|_| view.to_owned(), |own| own.name);
    let options = FoldOptions {
        workspace: made.workspace.filter(|w| !w.is_empty()),
        ..FoldOptions::default()
    };
    let within = closure(source, made.head_ops, false, &HashSet::new())?;
    // What was contended or lost is not part of what it was built on, but may have had a say.
    for within in [Some(&within), None] {
        let scope = Scope {
            within,
            gaps: true,
            lenient: true,
            filter: FILTER,
            ..Scope::default()
        };
        let fold = fold(source, &trust, &name, &options, scope)?;
        if fold.reduction.tree_hash == made.tree_hash {
            return Ok(Some((name, fold)));
        }
    }
    Ok(None)
}

/// The state of the view `name` when nothing had been made but `heads` and what they were built on.
pub fn fold_at(store: &ObjectStore, name: &str, heads: Vec<String>) -> Result<Fold, RepoError> {
    fold_from(Source::new(store), name, heads)
}

/// [`fold_at`] of what `source` reads.
pub(crate) fn fold_from(source: Source, name: &str, heads: Vec<String>) -> Result<Fold, RepoError> {
    source.go_on()?;
    let trust = Trust::load(&source)?;
    let within = closure(source, heads, false, &HashSet::new())?;
    let scope = Scope {
        within: Some(&within),
        gaps: true,
        lenient: true,
        filter: FILTER,
        ..Scope::default()
    };
    fold(source, &trust, name, &FoldOptions::default(), scope)
}

/// Whether edits are set aside where one file has too many, see [`Scope::filter`]. Whatever folds a
/// view has to do the same.
pub(crate) const FILTER: bool = true;

/// What to take for given in a [`fold`].
#[derive(Clone, Copy, Default)]
pub(crate) struct Scope<'a> {
    /// There are no operations but these.
    pub within: Option<&'a HashSet<String>>,
    /// These are the operations that the protected head of the view was built on, and its own.
    pub head: Option<&'a HashSet<String>>,
    /// Do not mind if what a protected head was built on has not all arrived: whoever asks looks at
    /// that.
    pub gaps: bool,
    /// See [`Records::lenient`].
    pub lenient: bool,
    /// Set concurrent edits of a file aside where there are too many, instead of failing.
    pub filter: bool,
    /// See [`Records::until`].
    pub until: Option<&'a str>,
}

/// [`fold_view`], by the word of `trust`.
pub(crate) fn fold(
    store: Source,
    trust: &Trust,
    name: &str,
    options: &FoldOptions,
    scope: Scope,
) -> Result<Fold, RepoError> {
    let mut found = gather(store, trust, name, options, scope)?;
    let heard = hear(&mut found)?;
    let filtered = found.reduce_all(&heard, &heard.standing(&found.ops))?;
    let (set_aside, unmerged) = found.left_out(&filtered);
    let mut fold = Fold {
        edits: Edits::of(&found.ops, &filtered.reduction),
        reduction: filtered.reduction,
        file_conflicts: filtered.file_conflicts,
        set_aside,
        unmerged,
        unmerged_ops: filtered.unmerged_ops,
        pending: found.pending,
        missing: found.missing,
        weakened: Listed::default(),
        unchecked: None,
        unknown: found.unknown,
        absent_elsewhere: found.absent_elsewhere,
        overlong: found.overlong,
        governed: trust.is_governed(),
        malformed: found.records.malformed,
        untrusted: heard.untrusted,
        unverified_memberships: trust.unverified().to_vec(),
    };
    let held = found.quarantined.into_iter();
    let held = held.map(|oid| (oid, OperationStatus::Quarantined));
    fold.reduction.statuses.extend(held);
    Ok(fold)
}

/// The operations of a view that are reduced, and what they name.
pub(crate) struct Gathered<'a> {
    pub records: Records<'a>,
    pub ops: Vec<Operation>,
    intents: HashMap<String, Intent>,
    contents: Contents,
    /// Which statuses reach the tree.
    project: Vec<OperationStatus>,
    quarantined: Vec<String>,
    pending: Vec<String>,
    missing: Vec<Missing>,
    unknown: Vec<Unknown>,
    absent_elsewhere: Listed<Absent>,
    overlong: Listed<String>,
    /// What setting edits aside goes by, if that is done.
    filter: Option<Known>,
}

/// See [`Filter`].
#[derive(Default)]
struct Known {
    settled: HashSet<String>,
    people: HashMap<String, Vec<String>>,
    held: HashMap<String, Oids>,
}

impl Known {
    /// Find out who answers for each of `ops`, and which of them are part of the protected head.
    fn of(
        records: &Records,
        ops: &[Operation],
        held: HashMap<String, Oids>,
    ) -> Result<Self, RepoError> {
        let mut known = Self {
            held,
            ..Self::default()
        };
        let (trust, head) = (records.trust, records.own_head()?);
        // One name for each person, and the one that stands for each name.
        let mut people: Vec<String> = Vec::new();
        let mut names: HashMap<String, usize> = HashMap::new();
        let mut person = |name: &str| {
            let at = names.get(name).copied().unwrap_or_else(|| {
                let same = people.iter().position(|p| trust.same_person(p, name));
                let at = same.unwrap_or(people.len());
                if at == people.len() {
                    people.push(name.to_owned());
                }
                names.insert(name.to_owned(), at);
                at
            });
            people[at].clone()
        };
        for op in ops {
            records.store.go_on()?;
            let Some(oid) = op.oid.as_deref() else {
                continue;
            };
            if head.contains(oid) {
                known.settled.insert(oid.to_owned());
            }
            // Whoever promoted what no member signed answers for it.
            let who = match records.promoters(oid) {
                Some(promoters) => promoters.iter().map(|p| person(p)).collect(),
                None => vec![person(&op.actor.id)],
            };
            known.people.insert(oid.to_owned(), who);
        }
        Ok(known)
    }
}

/// Pick what the view `name` holds.
pub(crate) fn gather<'a>(
    store: Source<'a>,
    trust: &'a Trust,
    name: &'a str,
    options: &FoldOptions,
    scope: Scope<'a>,
) -> Result<Gathered<'a>, RepoError> {
    let query = get_view(&store, name)?.query;
    let mut records = Records::new(store, trust, name);
    (records.head, records.lenient) = (scope.head, scope.lenient);
    records.until = scope.until;
    let workspace = options.workspace.as_deref();
    let mut found = select(&mut records, &query, workspace, scope.within)?;
    let mut pending = Vec::new();
    let waiting = not_arrived(store, &found)?;
    let overlong = found.iter().filter(|f| f.overlong);
    let overlong = overlong.map(|f| f.oid.clone()).collect();
    let mut absent_elsewhere = match scope.gaps {
        true => Vec::new(),
        false => check_settled(store, name, &found, &waiting)?,
    };
    hold_back(store, &mut found, &waiting, &mut pending)?;
    let intents = intents(&mut records, found.iter().filter_map(|f| f.op.as_ref()))?;
    for f in &mut found {
        f.op.take_if(|op| is_unclear(op, &intents));
    }
    let intents = intents.into_iter();
    let intents = intents.filter_map(|(oid, i)| Some((oid, i?))).collect();
    let (contents, waiting, missing, unknown) = contents(&mut records, &mut found)?;
    hold_back(store, &mut found, &waiting, &mut pending)?;
    pending.sort();
    let (mut ops, mut quarantined) = (Vec::new(), Vec::new());
    let mut held = HashMap::new();
    for found in found {
        match found.op {
            Some(op) => ops.push(op),
            None => {
                if scope.filter {
                    held.insert(found.oid.clone(), found.deps);
                }
                quarantined.push(found.oid);
            }
        }
    }
    let filter = match scope.filter {
        true => Some(Known::of(&records, &ops, held)?),
        false => None,
    };

    absent_elsewhere.append(&mut records.unusable);
    absent_elsewhere.sort();
    absent_elsewhere.dedup();
    let statuses = options.include_statuses.clone();
    Ok(Gathered {
        records,
        ops,
        intents,
        contents,
        project: statuses.unwrap_or(query.include_statuses),
        quarantined,
        pending,
        missing,
        unknown,
        absent_elsewhere: absent_elsewhere.into_iter().collect(),
        overlong,
        filter,
    })
}

/// An operation of a view.
struct Found<'a> {
    oid: String,
    /// Who signed it.
    by: Option<Voucher<'a>>,
    /// What it was built on, unless it is `overlong`. Those with the same share it, see
    /// [`place_of`].
    deps: Oids,
    /// It is held back and names too many others to keep them.
    overlong: bool,
    /// `None` if it is held back.
    op: Option<Operation>,
}

/// Tells lists apart by where they are.
fn place_of(list: &Oids) -> (*const String, usize) {
    (list.as_ptr(), list.len())
}

/// How many bytes may be kept of what operations that are held back were built on. Whoever wrote
/// them does not count, so they must not take anything away from the others, nor stop them. That is
/// also why these lists are shared only among themselves.
const HELD_BACK_BYTES: u64 = if cfg!(test) { 8 << 10 } else { 64 << 20 };

/// What operations that are held back were built on.
#[derive(Default)]
struct HeldBack {
    bytes: u64,
    /// By their size, then by what they say, with the places of the operations that name them.
    lists: BTreeMap<(u64, Oids), Vec<usize>>,
}

impl HeldBack {
    /// The one copy there is of `list`, for the operation at `place`.
    fn add(&mut self, list: Oids, place: usize) -> Oids {
        let list = (size_of_names(&list), list);
        if let Some(((_, known), _)) = self.lists.get_key_value(&list) {
            let known = known.clone();
            self.lists.entry(list).or_default().push(place);
            return known;
        }
        self.bytes += list.0;
        let own = list.1.clone();
        self.lists.insert(list, vec![place]);
        own
    }

    /// Take out the longest list if there is too much. Which are left in the end does not depend on
    /// the order they came in.
    fn drop_longest(&mut self) -> Option<Vec<usize>> {
        if self.bytes <= HELD_BACK_BYTES {
            return None;
        }
        let ((size, _), places) = self.lists.pop_last()?;
        self.bytes -= size;
        Some(places)
    }
}

/// The operations that `query` asks for. They are looked at one by one, so that no more than what
/// is needed of each is held at a time.
fn select<'a>(
    records: &mut Records<'a>,
    query: &ViewQuery,
    workspace: Option<&str>,
    within: Option<&HashSet<String>>,
) -> Result<Vec<Found<'a>>, RepoError> {
    let store = records.store;
    let line = query.line.as_deref().unwrap_or("main");
    let landed = landed(store)?;
    let inherited = inherited(store, line)?;
    let visible = |oid: &str, on: &str, ws: Option<&str>| {
        (on == line || inherited.contains(oid))
            && ws.is_none_or(|w| w.is_empty() || Some(w) == workspace || landed.contains(w))
    };
    let none_of = |list: &Option<Vec<String>>| -> HashSet<String> {
        list.iter().flatten().cloned().collect()
    };
    let excluded = none_of(&query.exclude_ops);
    let (intents, sessions) = (none_of(&query.intent_oids), none_of(&query.session_oids));
    let asked = |only: &HashSet<String>, op: &Value, field| {
        only.is_empty() || op.str_field(field).is_some_and(|v| only.contains(v))
    };

    // The log saves reading what cannot be in the view. It does not tell what there is: a line
    // may be missing from it.
    let logged = store.read_op_log()?.into_iter();
    let logged: HashMap<String, _> = logged.filter_map(|e| Some((e.oid, e.meta?))).collect();
    let mut found: Vec<Found> = Vec::new();
    let mut held_back = HeldBack::default();
    for oid in store.oids("operation")? {
        let skip = logged
            .get(&oid)
            .is_some_and(|m| !visible(&oid, &m.line, m.workspace.as_deref()));
        let outside = within.is_some_and(|w| !w.contains(&oid));
        if skip || outside || excluded.contains(&oid) {
            continue;
        }
        let op = match if_present(read_operation(store, &oid)) {
            // Left out like any other malformed one, unless it counts: then the tree would not be
            // the right one without it.
            Err(e @ RepoError::Malformed { .. }) => {
                if records.is_accepted(&oid)? {
                    return Err(e);
                }
                records.malformed.push(oid);
                continue;
            }
            op => op?,
        };
        let Some(op) = op else {
            continue;
        };
        let on = op.str_field("line").unwrap_or("main");
        if visible(&oid, on, op.str_field("workspace"))
            && asked(&intents, &op, "intentOid")
            && asked(&sessions, &op, "sessionOid")
        {
            let (kept, by) = records.operation_by(&oid, &op)?;
            records.hold(128, by)?;
            let deps = match &kept {
                Some(op) => op.causal_deps.clone(),
                None => {
                    let deps: Vec<String> = deps(&op).map(str::to_owned).collect();
                    held_back.add(deps.into(), found.len())
                }
            };
            found.push(Found {
                oid,
                by,
                deps,
                overlong: false,
                op: kept,
            });
            while let Some(places) = held_back.drop_longest() {
                for i in places {
                    (found[i].deps, found[i].overlong) = (Oids::default(), true);
                }
            }
        }
    }
    Ok(found)
}

/// What the line `name` had when it was forked.
fn inherited(store: Source, name: &str) -> Result<HashSet<String>, RepoError> {
    let Some(oid) = store.get_ref(&format!("line:{name}"))? else {
        return Ok(HashSet::new());
    };
    let line: Line = read_typed(store, &oid, "line")?;
    let Some(fork) = line.fork_checkpoint_oid else {
        return Ok(HashSet::new());
    };
    let fork: Checkpoint = read_typed(store, &fork, "checkpoint")?;
    closure(store, fork.head_ops, false, &HashSet::new())
}

/// Which of `found` were built on an operation that has not arrived. One that is stored but not
/// among `found`, such as an operation of another line, has arrived. Of one that is `overlong`
/// nobody can tell, so it is among them.
fn not_arrived(store: Source, found: &[Found]) -> Result<Vec<usize>, RepoError> {
    let mut arrived: HashMap<&str, bool> = found.iter().map(|f| (f.oid.as_str(), true)).collect();
    let mut waiting = Vec::new();
    // Whether something in a list has not arrived.
    let mut lacking: HashMap<_, bool> = HashMap::new();
    for (i, f) in found.iter().enumerate() {
        if f.overlong {
            waiting.push(i);
        }
        if let Some(&lacks) = lacking.get(&place_of(&f.deps)) {
            waiting.extend(lacks.then_some(i));
            continue;
        }
        store.go_on()?;
        lacking.insert(place_of(&f.deps), false);
        for dep in f.deps.iter().map(String::as_str) {
            let here = match arrived.get(dep) {
                Some(here) => *here,
                None => {
                    let here = store.has(dep)?;
                    arrived.insert(dep, here);
                    here
                }
            };
            if !here {
                waiting.push(i);
                lacking.insert(place_of(&f.deps), true);
                break;
            }
        }
    }
    Ok(waiting)
}

/// Fail if something that was settled would be left out because not all of it has arrived: something
/// that the protected head of the view `name` was built on, or that an operation of `found` was
/// which is part of another protected head. `waiting` is what [`not_arrived`] says about `found`.
/// Returns what else is absent below the other protected heads, or cannot be read.
fn check_settled(
    store: Source,
    name: &str,
    found: &[Found],
    waiting: &[usize],
) -> Result<Vec<Absent>, RepoError> {
    // What is in the view does not have to be read again.
    let known = found.iter().filter(|f| !f.overlong);
    let known: HashMap<&str, &Found> = known.map(|f| (f.oid.as_str(), f)).collect();
    let own = format!("head:{name}");
    let mut absent = Vec::new();
    if let Some(head) = store.get_ref(&own)? {
        let op_oids = checkpoint(store, &head)?.head_ops;
        absent = absent_below(store, vec![(head, op_oids)], &known, false)?.0;
    }
    let mut elsewhere = Vec::new();
    if absent.is_empty() {
        let mut others = Vec::new();
        for (of, oid) in store.list_refs()? {
            if of.starts_with("head:") && of != own {
                match checkpoint(store, &oid) {
                    Ok(head) => others.push((oid, head.head_ops)),
                    Err(e) if is_unusable(&e) => {
                        elsewhere.push(Absent { named_by: of, oid });
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        let (below, settled) = absent_below(store, others, &known, true)?;
        elsewhere.extend(below);
        // Whether anything else that is absent belongs to this view cannot be told. Many can name
        // the same, so only as many are kept as are listed.
        let mut lists: HashMap<_, Vec<&str>> = HashMap::new();
        let (mut count, mut first) = (0, BinaryHeap::new());
        for f in waiting.iter().map(|&i| &found[i]) {
            if !settled.contains(&f.oid) {
                continue;
            }
            let lacking = match lists.entry(place_of(&f.deps)) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(new) => {
                    let mut lacking = Vec::new();
                    for dep in f.deps.iter().map(String::as_str) {
                        if !known.contains_key(dep) && !store.has(dep)? {
                            lacking.push(dep);
                        }
                    }
                    lacking.sort_unstable();
                    new.insert(lacking)
                }
            };
            count += lacking.len();
            for dep in lacking.iter().take(Listed::<Absent>::MAX) {
                first.push((f.oid.as_str(), *dep));
                if first.len() > Listed::<Absent>::MAX {
                    first.pop();
                }
            }
        }
        if count > 0 {
            let first = first.into_sorted_vec().into_iter();
            let first = first.map(|(named_by, oid)| Absent {
                named_by: named_by.to_owned(),
                oid: oid.to_owned(),
            });
            let first = first.collect();
            return Err(RepoError::Incomplete(Listed { count, first }));
        }
    }
    if absent.is_empty() {
        return Ok(elsewhere);
    }
    absent.sort();
    Err(RepoError::Incomplete(absent.into_iter().collect()))
}

/// What `heads`, checkpoints with their operations, were built on, however indirectly, and is not
/// stored. Only operations are followed, and those in `known` are not read. If `lenient`, one that
/// cannot be read is taken for absent. Also returns everything they were built on.
fn absent_below(
    store: Source,
    heads: Vec<(String, Vec<String>)>,
    known: &HashMap<&str, &Found>,
    lenient: bool,
) -> Result<(Vec<Absent>, HashSet<String>), RepoError> {
    let mut absent = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    // Each with what names it.
    let mut todo: Vec<(Rc<str>, String)> = Vec::new();
    let mut look = |named_by: &str, named: &[String], todo: &mut Vec<(Rc<str>, String)>| {
        let by: Rc<str> = named_by.into();
        for oid in named {
            if seen.contains(oid) {
                continue;
            }
            seen.insert(oid.clone());
            if !known.contains_key(oid.as_str()) && !store.has(oid)? {
                absent.push(Absent {
                    named_by: named_by.to_owned(),
                    oid: oid.clone(),
                });
            } else if is_oid_of("operation", oid) {
                todo.push((by.clone(), oid.clone()));
            }
        }
        Ok::<_, RepoError>(())
    };
    for (head, ops) in heads {
        look(&head, &ops, &mut todo)?;
    }
    let mut unread = Vec::new();
    let mut lists = HashSet::new();
    while let Some((by, oid)) = todo.pop() {
        store.go_on()?;
        match known.get(oid.as_str()) {
            Some(f) if lists.insert(place_of(&f.deps)) => look(&oid, &f.deps, &mut todo)?,
            Some(_) => {}
            None => {
                let op = match read_operation(store, &oid) {
                    Err(e) if lenient && is_unusable(&e) => {
                        let named_by = by.to_string();
                        unread.push(Absent { named_by, oid });
                        continue;
                    }
                    op => op?,
                };
                let deps: Vec<String> = deps(&op).map(str::to_owned).collect();
                look(&oid, &deps, &mut todo)?;
            }
        }
    }
    absent.append(&mut unread);
    Ok((absent, seen))
}

/// Move `waiting`, which are places in `found`, to `pending`, and with them everything that was
/// built on them, however indirectly. Applied without them, it would give a tree that never was.
/// The lists of `found` are gone through once each.
fn hold_back(
    store: Source,
    found: &mut Vec<Found>,
    waiting: &[usize],
    pending: &mut Vec<String>,
) -> Result<(), RepoError> {
    if waiting.is_empty() {
        return Ok(());
    }
    let places = found.iter().enumerate();
    let index: HashMap<&str, usize> = places.map(|(i, f)| (f.oid.as_str(), i)).collect();
    // Each list with the operations that were built on it, and the lists that name each operation.
    let mut lists: Vec<Vec<usize>> = Vec::new();
    let mut numbers: HashMap<_, usize> = HashMap::new();
    let mut named_in: Vec<Vec<usize>> = vec![Vec::new(); found.len()];
    for (i, f) in found.iter().enumerate() {
        let number = *numbers.entry(place_of(&f.deps)).or_insert(lists.len());
        if number == lists.len() {
            store.go_on()?;
            lists.push(Vec::new());
            for dep in f.deps.iter() {
                if let Some(&d) = index.get(dep.as_str()) {
                    named_in[d].push(number);
                }
            }
        }
        lists[number].push(i);
    }
    let mut waits = vec![false; found.len()];
    let mut todo = waiting.to_vec();
    while let Some(i) = todo.pop() {
        if !std::mem::replace(&mut waits[i], true) {
            for list in std::mem::take(&mut named_in[i]) {
                todo.append(&mut lists[list]);
            }
        }
    }
    let mut waits = waits.into_iter();
    found.retain_mut(|f| {
        let waits = waits.next() == Some(true);
        if waits {
            pending.push(std::mem::take(&mut f.oid));
        }
        !waits
    });
    Ok(())
}

/// The intents of `ops`, as far as they are stored, with `None` in place of a malformed one.
pub(crate) type Intents = HashMap<String, Option<Intent>>;

/// Read the intents of `ops`.
pub(crate) fn intents<'a>(
    records: &mut Records,
    ops: impl IntoIterator<Item = &'a Operation>,
) -> Result<Intents, RepoError> {
    let mut intents = Intents::new();
    for op in ops {
        let oid = &op.intent_oid;
        if intents.contains_key(oid) {
            continue;
        }
        let intent = match if_present(read(records.store, oid)) {
            Err(RepoError::Malformed { .. }) => {
                records.malformed.push(oid.clone());
                intents.insert(oid.clone(), None);
                continue;
            }
            intent => intent?,
        };
        if let Some(intent) = intent
            && intent.str_field("type") == Some("intent")
        {
            let intent = records.keep(oid, &intent, records.user_of(oid))?;
            intents.insert(oid.clone(), intent);
        }
    }
    Ok(intents)
}

/// Whether `op` has to be held back for its intent. An intent can forbid to break the public API.
/// If it is malformed nobody can tell, so an operation that does break it does not count. It says
/// nothing about the others.
pub(crate) fn is_unclear(op: &Operation, intents: &Intents) -> bool {
    let breaks = op.effects.as_ref().and_then(|e| e.breaks_public_api);
    breaks == Some(true) && matches!(intents.get(&op.intent_oid), Some(None))
}

/// The contents that `found` name. An operation that names a malformed one is held back. One that
/// names one that has not arrived is returned, by its place in `found` and with what is missing,
/// unless it is part of a protected head: then this is an error. The same goes for one of a kind that
/// is not known, whose contents are not looked at, except that it may not be promoted either.
#[allow(clippy::type_complexity)]
fn contents<'a>(
    records: &mut Records<'a>,
    found: &mut [Found<'a>],
) -> Result<(Contents, Vec<usize>, Vec<Missing>, Vec<Unknown>), RepoError> {
    let mut contents = Contents::default();
    let (mut waiting, mut missing, mut unknown) = (Vec::new(), Vec::new(), Vec::new());
    for (i, f) in found.iter_mut().enumerate() {
        let Some(op) = &f.op else {
            continue;
        };
        if let OperationKind::Other(kind) = &op.body.kind {
            let (oid, kind) = (f.oid.clone(), kind.clone());
            if records.is_accepted(&oid)? {
                return Err(ReduceError::UnknownKind { oid, kind }.into());
            }
            waiting.push(i);
            unknown.push(Unknown {
                operation: oid,
                kind,
            });
            continue;
        }
        match contents.add(records, op, f.by)? {
            Reading::Read => {}
            Reading::Malformed => {
                f.op = None;
                records.malformed.push(f.oid.clone());
            }
            Reading::Missing(blob) => {
                let operation = f.oid.clone();
                if records.is_settled(&operation)? {
                    let source = Box::new(StoreError::NotFound(blob).into());
                    return Err(RepoError::Content { operation, source });
                }
                waiting.push(i);
                missing.push(Missing { operation, blob });
            }
        }
    }
    missing.sort_by(|a, b| a.operation.cmp(&b.operation));
    unknown.sort_by(|a, b| a.operation.cmp(&b.operation));
    Ok((contents, waiting, missing, unknown))
}

/// What counts of everything that was said about the operations of a view.
pub(crate) struct Heard {
    pub policy: Policy,
    pub evidence: Vec<Evidence>,
    pub decisions: Vec<Decision>,
    /// See [`ReduceInput::authority`].
    pub authority: Vec<i64>,
    pub lifting: Lifting,
    /// How often operations passed besides what `evidence` says. It only adds to the standing of
    /// their authors.
    pub more: HashMap<String, i64>,
    /// How much does not count for lack of a signature.
    untrusted: usize,
}

/// Read what the store has to say about the operations in `found`.
pub(crate) fn hear(found: &mut Gathered) -> Result<Heard, RepoError> {
    let (records, ops) = (&mut found.records, &found.ops);
    let policy: Policy = active_policy(&records.store)?;
    let signed = policy.require_signed_evidence == Some(true);
    let (mut evidence, no_evidence) = evidence_for(records, ops, signed)?;
    let signed = policy.require_signed_decisions == Some(true);
    let (mut decisions, no_decisions) =
        records.read::<Decision>("decision", &RoleName::Reviewer, signed)?;
    if let Some(until) = records.until {
        evidence.retain(|e| e.what.created_at.as_str() <= until);
        decisions.retain(|d| d.what.created_at.as_str() <= until);
    }

    let authority: Vec<i64> = decisions.iter().map(|d| d.weight).collect();
    let decisions: Vec<Decision> = decisions.into_iter().map(|d| d.what).collect();
    let evidence: Vec<Evidence> = evidence.into_iter().map(|e| e.what).collect();
    let (evidence, lifting) = by_others(records, ops, evidence)?;
    Ok(Heard {
        policy,
        evidence,
        decisions,
        authority,
        lifting,
        more: HashMap::new(),
        untrusted: no_evidence + no_decisions,
    })
}

impl Heard {
    /// The standing of the authors of `ops`.
    pub fn standing(&self, ops: &[Operation]) -> HashMap<String, i64> {
        compute_reliability_with(ops, &self.evidence, &self.decisions, &self.more)
    }
}

impl Gathered<'_> {
    /// How many bytes the contents take up that the operations name.
    pub fn content_bytes(&self) -> u64 {
        let sizes = self.contents.blobs.values();
        sizes.map(|bytes| bytes.len() as u64).sum()
    }

    /// Reduce the operations by what was `heard` about them.
    pub fn reduce(&self, heard: &Heard) -> Result<(Reduction, Vec<FileConflict>), RepoError> {
        self.reduce_with(heard, &heard.standing(&self.ops))
    }

    /// [`reduce`](Self::reduce) where the authors stand as `reliability` says.
    pub fn reduce_with(
        &self,
        heard: &Heard,
        reliability: &HashMap<String, i64>,
    ) -> Result<(Reduction, Vec<FileConflict>), RepoError> {
        let filtered = self.reduce_all(heard, reliability)?;
        Ok((filtered.reduction, filtered.file_conflicts))
    }

    /// The operations and the files that are left out because there is too much to merge.
    pub fn without(
        &self,
        heard: &Heard,
        reliability: &HashMap<String, i64>,
    ) -> Result<(Vec<String>, Vec<String>), RepoError> {
        let filtered = self.reduce_all(heard, reliability)?;
        let ops = filtered.set_aside.into_iter().map(|a| a.op);
        let files = filtered.unmerged.into_iter().map(|(file, _)| file);
        Ok((ops.collect(), files.collect()))
    }

    /// What `filtered` leaves out.
    fn left_out(&self, filtered: &Filtered) -> (Vec<SetAside>, Vec<Unmerged>) {
        let people = self.filter.as_ref().map(|known| &known.people);
        let set_aside = filtered.set_aside.iter().map(|a| SetAside {
            operation: a.op.clone(),
            file: a.file.clone(),
            by: people
                .and_then(|p| p.get(&a.op))
                .cloned()
                .unwrap_or_default(),
            limit: a.limit,
        });
        let unmerged = filtered.unmerged.iter().map(|(file, limit)| Unmerged {
            file: file.clone(),
            limit: *limit,
        });
        (set_aside.collect(), unmerged.collect())
    }

    /// [`reduce_with`](Self::reduce_with), with what is left out.
    fn reduce_all(
        &self,
        heard: &Heard,
        reliability: &HashMap<String, i64>,
    ) -> Result<Filtered, RepoError> {
        let input = ReduceInput {
            ops: &self.ops,
            evidence: &heard.evidence,
            decisions: &heard.decisions,
            intents: &self.intents,
            policy: &heard.policy,
            project: &self.project,
            blobs: &self.contents.blobs,
            reliability,
            authority: &heard.authority,
            lifting: &heard.lifting,
        };
        let stop = self.records.store.stop();
        let reduced = match &self.filter {
            None => materialize_within(input, &max_of, stop)
                .map(|(reduction, file_conflicts)| Filtered::whole(reduction, file_conflicts))
                .map_err(Failed::from),
            Some(known) => {
                let filter = Filter {
                    settled: &known.settled,
                    people: &known.people,
                    held: &known.held,
                };
                materialize_filtered(input, filter, &max_of, stop)
            }
        };
        reduced.map_err(|Failed { source, shares }| match source {
            // Of the limits that only the reduction finds out about, the one where what is
            // counted of each key tells whose it is.
            ReduceError::LimitExceeded {
                limit: Limit::MergedAncestorBytes,
                ..
            } => self.records.too_much(source.into()),
            source if shares.is_empty() => source.into(),
            source => {
                let shares = shares.into_iter().take(RepoError::MAX_SHARES);
                let shares = shares.map(|(actor, amount)| SettledShare { actor, amount });
                RepoError::TooMuchSettled {
                    source,
                    shares: shares.collect(),
                }
            }
        })
    }
}

#[cfg(test)]
impl<'a> Gathered<'a> {
    /// `ops` with the contents `blobs`, which are nowhere stored.
    pub fn of(records: Records<'a>, ops: Vec<Operation>, blobs: HashMap<String, Vec<u8>>) -> Self {
        let mut contents = Contents::default();
        contents.blobs = blobs;
        Self {
            records,
            ops,
            intents: HashMap::new(),
            contents,
            project: vec![OperationStatus::Accepted],
            quarantined: Vec::new(),
            pending: Vec::new(),
            missing: Vec::new(),
            unknown: Vec::new(),
            absent_elsewhere: Listed::default(),
            overlong: Listed::default(),
            filter: None,
        }
    }
}

#[cfg(test)]
impl Heard {
    /// What the default policy makes of `evidence` and `decisions` of the same weight.
    pub fn of(evidence: Vec<Evidence>, decisions: Vec<Decision>) -> Self {
        Self {
            policy: avcs_reducer::policy::default_policy(""),
            evidence,
            authority: vec![0; decisions.len()],
            decisions,
            lifting: Vec::new(),
            more: HashMap::new(),
            untrusted: 0,
        }
    }
}

/// The evidence that counts for `ops`, and how much does not for lack of a signature. If `signed`,
/// none counts without a member's. When it was made is left only if [`Records::until`] asks for it.
fn evidence_for(
    records: &mut Records,
    ops: &[Operation],
    signed: bool,
) -> Result<(Vec<Said<Evidence>>, usize), RepoError> {
    let reduced: HashSet<&str> = ops.iter().filter_map(|op| op.oid.as_deref()).collect();
    let dated = records.until.is_some();
    let cut = |_: &Value, e: &mut Evidence| {
        let at = std::mem::take(&mut e.created_at);
        let bytes = cut(e, |op| reduced.contains(op))?;
        if !dated {
            return Some(bytes);
        }
        e.created_at = at;
        Some(bytes + e.created_at.len() as u64)
    };
    records.read_parts("evidence", &RoleName::Proposer, signed, cut)
}

/// Leave of `e` only what a reduction needs, for the operations that are `reduced`. Returns about how
/// many bytes that takes up, or `None` if it is about none of them.
pub(crate) fn cut(e: &mut Evidence, reduced: impl Fn(&str) -> bool) -> Option<u64> {
    e.for_ops.retain(|op| reduced(op));
    if e.for_ops.is_empty() {
        return None;
    }
    e.for_ops.shrink_to_fit();
    let nobody = Actor {
        kind: e.produced_by.kind.clone(),
        id: String::new(),
        model: None,
        name: None,
        email: None,
        extra: Default::default(),
    };
    let id = std::mem::take(&mut e.produced_by.id);
    e.produced_by = Actor { id, ..nobody };
    (e.command, e.detail, e.tree_hash) = (None, None, None);
    (e.oid, e.sig, e.created_at) = (None, None, String::new());
    e.extra.clear();
    let text = |s: &str| (size_of::<String>() + s.len()) as u64;
    let ops: u64 = e.for_ops.iter().map(|op| text(op)).sum();
    let names = [
        e.kind.as_str(),
        e.produced_by.kind.as_str(),
        &e.produced_by.id,
    ];
    Some(size_of::<Evidence>() as u64 + ops + names.map(text).iter().sum::<u64>())
}

/// See [`ReduceInput::lifting`].
pub(crate) type Lifting = Vec<(usize, String)>;

/// `evidence` without what its producers say about their own operations, under whatever name, and
/// without what they say for those that they promoted and no member signed. That such an operation
/// failed counts whoever says it.
///
/// Also returns what was taken out although it still satisfies a rule that demands evidence, see
/// [`ReduceInput::lifting`]: that an operation passed which is part of the protected head.
pub(crate) fn by_others(
    records: &Records,
    ops: &[Operation],
    mut evidence: Vec<Evidence>,
) -> Result<(Vec<Evidence>, Lifting), RepoError> {
    let mut lifting = Vec::new();
    let trust = records.trust;
    let authors = ops.iter().filter_map(|op| Some((op.oid.as_deref()?, op)));
    let authors: HashMap<&str, &str> = authors.map(|(oid, op)| (oid, &*op.actor.id)).collect();
    for (i, e) in evidence.iter_mut().enumerate() {
        records.store.go_on()?;
        let producer = &e.produced_by.id;
        let own = |op: &str| {
            let author = authors.get(op);
            author.is_some_and(|a| trust.same_person(a, producer))
        };
        let failed = e.result == EvidenceResult::Fail;
        let passed = e.result == EvidenceResult::Pass;
        let promoted = |op: &str| {
            let mut promoters = records.promoters(op).unwrap_or_default().iter();
            promoters.any(|p| trust.same_person(p, producer))
        };
        e.for_ops.retain(|op| {
            if own(op) {
                return false;
            }
            let counts = failed || !promoted(op);
            if !counts && passed && records.in_head(op) {
                lifting.push((i, op.clone()));
            }
            counts
        });
    }
    Ok((evidence, lifting))
}

#[cfg(test)]
mod tests {
    use avcs_core::identity::Keypair;
    use serde_json::json;

    use super::*;
    use crate::finalize::common::Repo;
    use crate::read::OTHER_MAX;

    #[test]
    fn selecting_stops_at_the_limits() {
        let dir = std::env::temp_dir().join(format!("avcs-repo-select-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        for n in [1, 2] {
            let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": "a" },
                "target": { "entityKind": "file", "entityId": "f" }, "body": { "kind": "note" },
                "causalDeps": ["a", "b"], "declaredPurpose": "p", "lamport": n, "createdAt": "t" });
            store.put(&op.into()).unwrap();
        }
        let trust = Trust::load(&store).unwrap();
        let query = get_view(&store, "main").unwrap().query;
        let run = |operations, deps, bytes| {
            let mut records = Records::new(Source::new(&store), &trust, "main");
            (records.operations.max, records.held.max) = (operations, bytes);
            records.deps.max = deps;
            let found = select(&mut records, &query, None, None);
            found.map(|f| f.len()).map_err(|e| e.limit())
        };
        assert_eq!(run(2, 4, 1 << 20), Ok(2));
        assert_eq!(run(1, 4, 1 << 20), Err(Some(Limit::Operations)));
        // Both name the same, and it counts each time.
        assert_eq!(run(2, 3, 1 << 20), Err(Some(Limit::CausalDeps)));
        assert_eq!(run(2, 4, 1 << 10), Err(Some(Limit::ObjectBytes)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evidence_takes_up_what_is_needed_of_it() {
        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let op = r.risky("a", "ai:a", Some(&ai));
        let result = |ops: &[String], key, fields: serde_json::Value| {
            let mut e = json!({ "type": "evidence", "forOps": ops, "kind": "unit_test",
                "result": "pass", "producedBy": { "kind": "ci_bot", "id": "ci:x" },
                "createdAt": "t" });
            let more = fields.as_object().unwrap().clone();
            e.as_object_mut().unwrap().extend(more);
            r.put(e, Some(key));
        };
        let read_until = |until, max| {
            let trust = Trust::load(&r.store).unwrap();
            let mut records = Records::new(Source::new(&r.store), &trust, "main");
            let ops = [read_operation(records.store, &op).unwrap()];
            let ops = ops.map(|o| records.operation(&op, &o).unwrap().unwrap());
            (records.held.max, records.until) = (max, until);
            evidence_for(&mut records, &ops, false)
        };
        let read = |max| read_until(None, max);
        let long = "x".repeat(20_000);
        for n in 0..40 {
            let by = json!({ "kind": "ci_bot", "id": "ci:x", "name": long, "more": [n] });
            let mut all = vec![op.clone()];
            all.extend((0..200).map(|i| format!("operation_{i}")));
            result(
                &all,
                &ci,
                json!({ "detail": long, "command": long, "treeHash": long, "more": [long],
                    "createdAt": long, "producedBy": by }),
            );
            // About something else altogether.
            result(
                &all[1..],
                &ci,
                json!({ "kind": long, "detail": n.to_string() }),
            );
        }
        let (kept, dropped) = read(100_000).unwrap();
        assert_eq!((kept.len(), dropped), (40, 0));
        assert!(kept.iter().all(|e| e.what.for_ops == [op.clone()]));
        assert!(kept.iter().all(|e| e.what.created_at.is_empty()));

        // When it was made is needed to leave out what is newer, and counts then.
        let (kept, _) = read_until(Some("t"), 1_000_000).unwrap();
        assert!(kept.iter().all(|e| e.what.created_at == long));
        let err = read_until(Some("t"), 40 * 20_000).err().unwrap();
        assert_eq!(err.limit(), Some(Limit::ObjectBytes));

        // What is needed counts, and it shows whose it is.
        let key = r.member("ci:x", "proposer");
        result(&vec![op.clone(); 2_000], &key, json!({}));
        let err = read(100_000).err().unwrap();
        assert_eq!(err.limit(), Some(Limit::ObjectBytes));
        let RepoError::TooMuch { shares, .. } = &err else {
            panic!("{err}")
        };
        assert_eq!(shares[0].actor, "ci:x");
        assert_eq!(shares[0].public_key, key.public_key);
        assert!(shares[0].bytes > 100_000 && shares.len() <= 3);
        read(1_000_000).unwrap();
        r.revoke("ci:x", "proposer", &key);
        let trust = Trust::load(&r.store).unwrap();
        let mut records = Records::new(Source::new(&r.store), &trust, "main");
        records.held.max = 100_000;
        let (kept, dropped) = evidence_for(&mut records, &[], false).unwrap();
        assert_eq!((kept.len(), dropped), (0, 1));
    }

    /// An operation of `ai:a` with the content `x`, built on `deps`.
    fn built_on(r: &Repo, path: &str, deps: &[String], key: &Keypair) -> String {
        let deps: Vec<&str> = deps.iter().map(String::as_str).collect();
        r.write_blob(path, &r.blob("x"), &deps, key)
    }

    fn folded(r: &Repo) -> Fold {
        fold_view(&r.store, "main", &FoldOptions::default()).unwrap()
    }

    fn some_oids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("operation_{i:032x}")).collect()
    }

    /// Edit `path` from `base` to a content of its own, built on `deps`.
    fn edit(r: &Repo, n: usize, base: &str, deps: &[&str], by: (&str, Option<&Keypair>)) -> String {
        let (actor, key) = by;
        let blob = r.blob(&format!("{actor} {n}\n2"));
        let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
            "actor": { "kind": "ai_agent", "id": actor },
            "target": { "entityKind": "file", "entityId": "f" },
            "body": { "kind": "edit_file", "path": "f", "blobOid": blob, "baseBlobOid": base },
            "causalDeps": deps, "declaredPurpose": "p", "lamport": n, "createdAt": "t" });
        r.put(op, key)
    }

    /// Those of `ops` that wait for a decision when edits are set aside.
    fn aside(r: &Repo, ops: &[String]) -> Vec<usize> {
        let trust = Trust::load(&r.store).unwrap();
        let folded = |filter| {
            let scope = Scope {
                filter,
                ..Scope::default()
            };
            let options = FoldOptions::default();
            fold(Source::new(&r.store), &trust, "main", &options, scope).unwrap()
        };
        let waits =
            |f: &Fold, i: &usize| f.reduction.statuses[&ops[*i]] == OperationStatus::NeedsDecision;
        let (without, with) = (folded(false), folded(true));
        assert!(!(0..ops.len()).any(|i| waits(&without, &i)));
        (0..ops.len()).filter(|i| waits(&with, i)).collect()
    }

    #[test]
    fn edits_are_counted_by_who_answers_for_them() {
        // Two names with one key are one person.
        let r = Repo::new();
        let (key, other) = (r.member("ai:a", "proposer"), r.member("ai:c", "proposer"));
        r.put(r.membership("ai:b", "proposer", &key), Some(&r.root));
        let base = r.blob("1\n2");
        let mut ops: Vec<String> = (0..10)
            .map(|n| edit(&r, n, &base, &[], (["ai:a", "ai:b"][n % 2], Some(&key))))
            .collect();
        ops.extend((10..18).map(|n| edit(&r, n, &base, &[], ("ai:c", Some(&other)))));
        assert_eq!(aside(&r, &ops), [8, 9]);
        // What is part of the head counts, but stays.
        r.protect(&[&ops[9]]);
        assert_eq!(aside(&r, &ops), [7, 8]);

        // Whoever promoted what nobody signed answers for it.
        let r = Repo::new();
        let (one, two) = (
            r.member("human:r", "reviewer"),
            r.member("human:s", "reviewer"),
        );
        let base = r.blob("1\n2");
        let names = ["ai:x", "ai:y", "ai:z"];
        let ops: Vec<String> = (0..9)
            .map(|n| edit(&r, n, &base, &[], (names[n % 3], None)))
            .collect();
        ops.iter().for_each(|op| r.promote(op, "human:r", &one));
        assert_eq!(aside(&r, &ops), [8]);
        // It stays if it is not too much for all of them.
        r.promote(&ops[8], "human:s", &two);
        assert_eq!(aside(&r, &ops), [0; 0]);
    }

    #[test]
    fn what_is_left_out_is_listed() {
        let r = Repo::new();
        let key = r.member("ai:a", "proposer");
        let base = r.blob("1\n2");
        let ops: Vec<String> = (0..9)
            .map(|n| edit(&r, n, &base, &[], ("ai:a", Some(&key))))
            .collect();
        let view = folded(&r);
        let aside = SetAside {
            operation: ops[8].clone(),
            file: "f".into(),
            by: vec!["ai:a".into()],
            limit: Limit::ConcurrentEdits,
        };
        assert_eq!((view.set_aside, view.unmerged), (vec![aside], vec![]));
        // It is not a side of the conflict that the others are in.
        assert_eq!(view.file_conflicts[0].ops, ops[..8]);
        let options: Vec<&String> = view.reduction.conflicts[0]
            .options
            .iter()
            .map(|o| &o.op_oid)
            .collect();
        assert_eq!(options, ops[..8].iter().collect::<Vec<_>>());

        // Nothing waits, but what was decided since takes room that there is not.
        let r = Repo::new();
        let (key, reviewer) = (
            r.member("ai:a", "proposer"),
            r.member("human:r", "reviewer"),
        );
        let base = r.blob("1\n2");
        let ops: Vec<String> = (0..4)
            .map(|n| edit(&r, n, &base, &[], ("ai:a", Some(&key))))
            .collect();
        r.protect(&[&ops[0], &ops[1], &ops[2]]);
        let decide = |chosen: &[&String], rejected: &[&String], at: &str| {
            r.put(
                json!({ "type": "decision", "conflictId": "c", "chosenOps": chosen,
                    "rejectedOps": rejected, "reason": "r", "createdAt": at,
                    "decidedBy": { "kind": "human", "id": "human:r" } }),
                Some(&reviewer),
            );
        };
        decide(&[&ops[3]], &[&ops[1]], "1");
        decide(&[], &[&ops[3]], "2");
        let before = folded(&r);
        assert_eq!((before.set_aside, before.unmerged), (vec![], vec![]));
        assert_eq!(
            before.reduction.statuses[&ops[1]],
            OperationStatus::Rejected
        );

        // The least that what is settled takes. Below that is an error, which tells whose it is.
        let mut most = 0;
        let view = loop {
            OTHER_MAX.set(Some((Limit::ComparedLines, most)));
            match fold_view(&r.store, "main", &FoldOptions::default()) {
                Ok(view) => break view,
                Err(e) => {
                    assert_eq!(e.limit(), Some(Limit::ComparedLines));
                    let RepoError::TooMuchSettled { source, shares } = &e else {
                        panic!("{e}");
                    };
                    assert_eq!(shares.len(), 1);
                    assert_eq!(shares[0].actor, "ai:a");
                    assert!(e.to_string().contains("that ai:a edited"), "{e}");
                    let ReduceError::LimitExceeded { max, actual, .. } = source else {
                        panic!("{e}");
                    };
                    assert_eq!(*max, most);
                    most = *actual;
                }
            }
        };
        OTHER_MAX.set(None);
        assert!(most > 0);
        let unmerged = Unmerged {
            file: "f".into(),
            limit: Limit::ComparedLines,
        };
        assert_eq!((view.set_aside, view.unmerged), (vec![], vec![unmerged]));
        assert_eq!(view.reduction.statuses[&ops[1]], OperationStatus::Accepted);
    }

    #[test]
    fn edits_that_follow_each_other_by_way_of_what_is_held_back_count_once() {
        let r = Repo::new();
        let (key, gone) = (r.member("ai:a", "proposer"), r.member("ai:b", "proposer"));
        let base = r.blob("1\n2");
        let (mut ops, mut last): (Vec<String>, Vec<String>) = Default::default();
        for n in 0..10 {
            let deps: Vec<&str> = last.iter().map(String::as_str).collect();
            let op = edit(&r, 2 * n, &base, &deps, ("ai:a", Some(&key)));
            last = vec![edit(&r, 2 * n + 1, &base, &[&op], ("ai:b", Some(&gone)))];
            ops.push(op);
        }
        r.revoke("ai:b", "proposer", &gone);
        assert_eq!(aside(&r, &ops), [0; 0]);
        // Without that they are ten.
        let alone = |n: usize| edit(&r, 100 + n, &base, &[], ("ai:a", Some(&key)));
        let ops: Vec<String> = (0..8).map(alone).collect();
        assert_eq!(aside(&r, &ops), [7]);
    }

    #[test]
    fn what_is_held_back_leaves_room_for_the_rest() {
        let r = Repo::new();
        let (ai, gone) = (r.member("ai:a", "proposer"), r.member("ai:a", "proposer"));
        let base = built_on(&r, "base", &[], &ai);
        // Lists of operations that are here, so that nothing waits for them.
        let long = |i: usize| vec![base.clone(); 60 + i];
        let short = built_on(&r, "short", std::slice::from_ref(&base), &gone);
        let longs: Vec<String> = (0..3)
            .map(|i| built_on(&r, &format!("long{i}"), &long(i), &gone))
            .collect();
        let on_short = built_on(&r, "on short", std::slice::from_ref(&short), &ai);
        let on_long: Vec<String> = longs
            .iter()
            .map(|l| built_on(&r, l, std::slice::from_ref(l), &ai))
            .collect();
        let above = built_on(&r, "above", &on_long[..1], &ai);
        assert!(folded(&r).pending.is_empty());
        assert_eq!(folded(&r).reduction.tree.len(), 10);

        r.revoke("ai:a", "proposer", &gone);
        let fold = folded(&r);
        // One fits next to the short one: the shortest of them.
        let left = [&longs[0]];
        assert!(fold.reduction.statuses.contains_key(left[0]));
        assert_eq!(fold.overlong.count, 2);
        assert!(
            fold.overlong
                .first
                .iter()
                .all(|o| longs.contains(o) && o != left[0])
        );
        assert!(!fold.pending.contains(&short));
        for (long, on) in longs.iter().zip(&on_long) {
            assert_eq!(fold.pending.contains(long), long != left[0]);
            assert_eq!(fold.pending.contains(on), long != left[0]);
        }
        assert_eq!(fold.pending.contains(&above), &longs[0] != left[0]);
        assert_eq!(
            fold.reduction.statuses[&short],
            OperationStatus::Quarantined
        );
        assert_eq!(
            fold.reduction.statuses[&on_short],
            OperationStatus::Accepted
        );
        assert!(fold.missing.is_empty() && fold.unknown.is_empty());
    }

    #[test]
    fn what_a_head_was_built_on_is_looked_for_whatever_is_held_back() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let below = built_on(&r, "below", &[], &ai);
        let mut deps = vec![below.clone(); 200];
        deps.push(some_oids(1).remove(0));
        // In the head, but malformed, so it is held back.
        let op = json!({ "type": "operation", "sessionOid": "s", "intentOid": r.intent(),
            "actor": { "kind": "ai_agent", "id": "ai:a" }, "body": { "kind": "note" },
            "causalDeps": deps, "declaredPurpose": 1, "lamport": 1, "createdAt": "t" });
        let head = r.put(op, Some(&ai));
        r.protect(&[&head]);
        let err = fold_view(&r.store, "main", &FoldOptions::default()).unwrap_err();
        let RepoError::Incomplete(absent) = err else {
            panic!("{err}")
        };
        assert_eq!(absent.first[0].named_by, head);
    }

    #[test]
    fn what_takes_up_memory_counts_for_whoever_signed_it() {
        let r = Repo::new();
        let (ai, gone) = (
            r.member("ai:a", "proposer"),
            r.member("ai:gone", "proposer"),
        );
        let other = r.member("ai:b", "proposer");
        let write = |by: &str, key: &Keypair, intent: &str, deps: &[String]| {
            r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": intent,
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": by },
                    "body": { "kind": "put_file", "path": by, "blobOid": r.blob("x") },
                    "causalDeps": deps, "declaredPurpose": "p", "lamport": 1, "createdAt": "t" }),
                Some(key),
            )
        };
        let heavy = json!({ "type": "intent", "title": "x".repeat(50_000), "owner": "o",
            "kind": "feature", "priority": "normal", "constraints": [], "successCriteria": [],
            "allowedScopes": [], "createdAt": "t" });
        let heavy = r.put(heavy, None);
        write("ai:a", &ai, &heavy, &[]);
        write("ai:b", &other, &r.intent(), &some_oids(1000));
        for i in 0..5 {
            write("ai:gone", &gone, &format!("i{i}"), &some_oids(300));
        }
        let shares = |r: &Repo| {
            let trust = Trust::load(&r.store).unwrap();
            let mut records = Records::new(Source::new(&r.store), &trust, "main");
            let query = get_view(&r.store, "main").unwrap().query;
            let found = select(&mut records, &query, None, None).unwrap();
            intents(&mut records, found.iter().filter_map(|f| f.op.as_ref())).unwrap();
            records.held.max = 0;
            let Err(RepoError::TooMuch { shares, .. }) = records.hold(1, None) else {
                panic!()
            };
            let shares = shares.into_iter();
            shares
                .map(|s| (s.actor.clone(), s))
                .collect::<HashMap<_, _>>()
        };
        let before = shares(&r);
        assert!(before["ai:a"].bytes > 50_000);
        // What it was built on, both as read and to follow it.
        assert!((1000 * 96..1100 * 96).contains(&before["ai:b"].bytes));
        // All of theirs were built on the same, which is kept once.
        assert!((300 * 96..3 * 300 * 96).contains(&before["ai:gone"].bytes));
        let counts = |s: &Share| (s.operations, s.deps);
        assert_eq!(counts(&before["ai:a"]), (1, 0));
        assert_eq!(counts(&before["ai:b"]), (1, 1000));
        assert_eq!(counts(&before["ai:gone"]), (5, 5 * 300));
        assert!(before.values().all(|s| !s.revoked));
        r.revoke("ai:gone", "proposer", &gone);
        let after = shares(&r);
        assert_eq!(after["ai:a"], before["ai:a"]);
        assert_eq!(after["ai:b"], before["ai:b"]);
        assert!(after["ai:gone"].revoked);
        assert_eq!(after["ai:gone"].public_key, gone.public_key);
        assert_eq!(after["ai:gone"].bytes, 5 * 128);
        assert_eq!(counts(&after["ai:gone"]), (0, 0));
    }

    /// What there is to say about the operations of `r`, within the limits that `set` sets.
    fn selected(r: &Repo, set: impl Fn(&mut Records)) -> Result<(u64, Vec<Share>), RepoError> {
        let trust = Trust::load(&r.store).unwrap();
        let mut records = Records::new(Source::new(&r.store), &trust, "main");
        set(&mut records);
        let query = get_view(&r.store, "main").unwrap().query;
        select(&mut records, &query, None, None)?;
        let held = records.held.sum();
        records.held.max = 0;
        match records.hold(0, None) {
            Err(RepoError::TooMuch { shares, .. }) => Ok((held, shares)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_list_counts_once_and_once_for_each_who_uses_it() {
        let list = some_oids(1000);
        let size = 1000 * 96 + 128;
        let held = |by: &[&str]| {
            let r = Repo::new();
            let keys = ["ai:a", "ai:b"].map(|m| (m, r.member(m, "proposer")));
            for (i, who) in by.iter().enumerate() {
                let key = &keys.iter().find(|k| k.0 == *who).unwrap().1;
                r.put(
                    json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                        "actor": { "kind": "ai_agent", "id": who },
                        "target": { "entityKind": "file", "entityId": "f" },
                        "body": { "kind": "note" }, "causalDeps": list, "declaredPurpose": "p",
                        "lamport": i, "createdAt": "t" }),
                    Some(key),
                );
            }
            let (held, shares) = selected(&r, |_| {}).unwrap();
            let shares = shares.into_iter().map(|s| (s.actor, s.bytes));
            (held, shares.collect::<HashMap<_, _>>())
        };
        let (one, of_one) = held(&["ai:a"]);
        let (two, of_two) = held(&["ai:a", "ai:a"]);
        let (both, of_both) = held(&["ai:a", "ai:b"]);
        let own = one - size;
        assert!(own < 10_000);
        assert_eq!((two, both), (size + 2 * own, size + 2 * own));
        assert_eq!(of_one["ai:a"], size + own);
        assert_eq!(of_two["ai:a"], size + 2 * own);
        // Nobody has less for what somebody else did before, nor more.
        assert_eq!(of_both["ai:a"], size + own);
        assert_eq!(of_both["ai:b"], size + own);
    }

    /// Fold `r` with `max` for what is held in memory; if that is too much, returns how much it was
    /// by then and whose.
    fn held_within(r: &Repo, max: u64) -> Result<Fold, (u64, HashMap<String, u64>)> {
        OTHER_MAX.set(Some((Limit::ObjectBytes, max)));
        let fold = fold_view(&r.store, "main", &FoldOptions::default());
        OTHER_MAX.set(None);
        fold.map_err(|e| {
            let RepoError::TooMuch { source, shares } = e else {
                panic!("{e}")
            };
            let ReduceError::LimitExceeded { limit, actual, .. } = source else {
                panic!("{source}")
            };
            assert_eq!(limit, Limit::ObjectBytes);
            let shares = shares.into_iter().map(|s| (s.actor, s.bytes));
            (actual, shares.collect())
        })
    }

    /// The least that [`held_within`] has to allow.
    fn least_held(r: &Repo) -> u64 {
        let (mut low, mut high) = (0, 1 << 24);
        assert!(held_within(r, high).is_ok());
        while low < high {
            let mid = (low + high) / 2;
            match held_within(r, mid) {
                Ok(_) => high = mid,
                Err(_) => low = mid + 1,
            }
        }
        low
    }

    fn put_file(r: &Repo, n: usize, blob: &str, (by, key): (&str, &Keypair)) {
        r.put(
            json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                "actor": { "kind": "ai_agent", "id": by },
                "target": { "entityKind": "file", "entityId": "f" },
                "body": { "kind": "put_file", "path": format!("f{n}"), "blobOid": blob },
                "causalDeps": [], "declaredPurpose": "p", "lamport": n, "createdAt": "t" }),
            Some(key),
        );
    }

    fn blob(r: &Repo, bytes: usize) -> String {
        let data = "YWJj".repeat(bytes / 3);
        r.put(
            json!({ "type": "blob", "data": data, "encoding": "base64" }),
            None,
        )
    }

    #[test]
    fn contents_count_together_with_the_records() {
        const SIZE: usize = 60_000;
        let folded = |by: &[(usize, usize)]| {
            let r = Repo::new();
            let keys = ["ai:a", "ai:b"].map(|m| (m, r.member(m, "proposer")));
            let blobs = [blob(&r, SIZE), blob(&r, 3)];
            for (n, &(who, content)) in by.iter().enumerate() {
                put_file(&r, n, &blobs[content], (keys[who].0, &keys[who].1));
            }
            // Counted last, when it is known whose everything else is.
            let ops = r.store.list_oids(Some("operation")).unwrap();
            let said = json!({ "type": "evidence", "forOps": ops, "kind": "unit_test",
                "result": "pass", "producedBy": { "kind": "human", "id": "ai:b" },
                "createdAt": "t" });
            r.put(said, Some(&keys[1].1));
            let least = least_held(&r);
            // What nobody can hold more of once everything was counted.
            let (most, shares) = held_within(&r, least - 1).unwrap_err();
            assert_eq!(most, least);
            (least, shares)
        };
        let (small, _) = folded(&[(0, 1), (0, 1)]);
        let (one, of_one) = folded(&[(0, 0), (0, 0)]);
        let more = SIZE as u64 - 3;
        // One content, however many name it, and for each who does.
        assert_eq!(one, small + more);
        let of_a = of_one["ai:a"];
        assert!((SIZE as u64..one).contains(&of_a), "{of_a}");
        let (both, of_both) = folded(&[(0, 0), (1, 0)]);
        assert_eq!(both, one);
        assert!(of_both.values().all(|b| *b > SIZE as u64));
        assert_eq!(of_both.len(), 2);
    }

    #[test]
    fn a_content_that_is_too_much_is_refused_before_it_is_put_together() {
        let r = Repo::new();
        let key = r.member("ai:a", "proposer");
        let part = blob(&r, 60_000);
        let whole = r.in_parts(&[part.as_str(); 50]);
        put_file(&r, 0, &whole, ("ai:a", &key));
        let least = least_held(&r);
        assert!(least > 50 * 60_000);
        // It is known after the second part, and whose it is.
        let (seen, shares) = held_within(&r, 100_000).unwrap_err();
        assert!((120_000..180_000).contains(&seen), "{seen}");
        assert_eq!(shares["ai:a"], seen);
        // How it is stored makes no difference.
        r.store.pack().unwrap();
        assert_eq!(held_within(&r, 100_000).unwrap_err(), (seen, shares));
        assert_eq!(least_held(&r), least);
    }

    #[test]
    fn a_content_that_is_not_kept_does_not_count() {
        let r = Repo::new();
        let key = r.member("ai:a", "proposer");
        for n in 0..3 {
            // Half of it is here, and different each time.
            let part = blob(&r, 60_000 + 3 * n);
            let lost = format!("blob_{n:032}");
            let whole = r.in_parts(&[part.as_str(), lost.as_str()]);
            put_file(&r, n, &whole, ("ai:a", &key));
        }
        // There has to be room for one at a time.
        let least = least_held(&r);
        assert!((60_000..100_000).contains(&least), "{least}");
    }

    #[test]
    fn too_many_operations_or_names_show_whose_they_are() {
        let r = Repo::new();
        let (a, b) = (r.member("ai:a", "proposer"), r.member("ai:b", "proposer"));
        let note = |by: &str, key: &Keypair, n: usize, deps: usize| {
            r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": "f" },
                    "body": { "kind": "note" }, "causalDeps": some_oids(deps),
                    "declaredPurpose": "p", "lamport": n, "createdAt": "t" }),
                Some(key),
            );
        };
        (0..6).for_each(|n| note("ai:a", &a, n, 1));
        (0..3).for_each(|n| note("ai:b", &b, n, 40));
        let largest = |set: &dyn Fn(&mut Records)| {
            let e = selected(&r, set).unwrap_err();
            let RepoError::TooMuch { shares, .. } = &e else {
                panic!("{e}")
            };
            (e.to_string(), shares[0].actor.clone())
        };
        let (all, deps) = (9, 6 + 3 * 40);
        assert!(selected(&r, |s| (s.operations.max, s.deps.max) = (all, deps)).is_ok());
        // Which one is read last depends on their oids, but not on how they are stored.
        let few = || largest(&|s| s.operations.max = all - 1);
        let names = || largest(&|s| s.deps.max = deps - 1);
        let (before, named) = (few(), names());
        assert_eq!(
            before.0,
            "too many operations: 9, at most 8, 6 of them signed by ai:a"
        );
        assert_eq!(before.1, "ai:a");
        assert_eq!(
            named.0,
            "too many causal_deps: 126, at most 125, 120 of them signed by ai:b"
        );
        let part = || largest(&|s| s.operations.max = 4);
        let part_before = part();
        r.store.pack().unwrap();
        assert_eq!((few(), names(), part()), (before, named, part_before));
        // Some in the pack, some not.
        note("ai:a", &a, 10, 2);
        let some = part();
        r.store.pack().unwrap();
        assert_eq!(part(), some);
    }

    #[test]
    fn too_much_to_follow_shows_who_names_the_most() {
        let r = Repo::new();
        let (a, b) = (r.member("ai:a", "proposer"), r.member("ai:b", "proposer"));
        let note = |by: &str, key: &Keypair, n: usize, deps: &[String]| {
            r.put(
                json!({ "type": "operation", "sessionOid": "s", "intentOid": "i",
                    "actor": { "kind": "ai_agent", "id": by },
                    "target": { "entityKind": "file", "entityId": "f" },
                    "body": { "kind": "note" }, "causalDeps": deps,
                    "declaredPurpose": "p", "lamport": n, "createdAt": "t" }),
                Some(key),
            )
        };
        // Many operations with one name each, and few with many.
        let mut ops = vec![note("ai:a", &a, 0, &[])];
        for n in 1..12 {
            ops.push(note("ai:a", &a, n, &ops[n - 1..]));
        }
        for n in 0..3 {
            note("ai:b", &b, 12 + n, &ops[n..]);
        }
        let fold = |limit, max| {
            OTHER_MAX.set(Some((limit, max)));
            let fold = fold_view(&r.store, "main", &FoldOptions::default());
            OTHER_MAX.set(None);
            fold
        };
        // 15 operations take one word.
        let all = 8 * (11 + 12 + 11 + 10);
        fold(Limit::MergedAncestorBytes, all).unwrap();
        let too_much = |max| {
            let e = fold(Limit::MergedAncestorBytes, max).unwrap_err();
            assert_eq!(e.limit(), Some(Limit::MergedAncestorBytes));
            let RepoError::TooMuch { shares, .. } = &e else {
                panic!("{e}")
            };
            (e.to_string(), shares.clone())
        };
        let before = [all - 1, all / 2, 0].map(too_much);
        for (text, shares) in &before {
            let of = |s: &Share| (s.actor.clone(), s.public_key.clone(), s.operations, s.deps);
            let [first, second] = &shares[..] else {
                panic!("{shares:?}")
            };
            assert_eq!(of(first), ("ai:b".into(), b.public_key.clone(), 3, 33));
            assert_eq!(of(second), ("ai:a".into(), a.public_key.clone(), 12, 11));
            let whose = ", 33 names of what operations were built on signed by ai:b";
            assert!(text.ends_with(whose), "{text}");
        }
        // Another limit of the reduction does not depend on what is counted of each key.
        let e = fold(Limit::AncestorBytes, 0).unwrap_err();
        assert!(matches!(e, RepoError::Reduce(_)), "{e}");
        assert_eq!(e.limit(), Some(Limit::AncestorBytes));

        r.store.pack().unwrap();
        assert_eq!([all - 1, all / 2, 0].map(too_much), before);
        // Without the key there is less to follow.
        r.revoke("ai:b", "proposer", &b);
        fold(Limit::MergedAncestorBytes, 8 * 11).unwrap();
    }

    #[test]
    fn which_lists_are_left_does_not_depend_on_the_order() {
        let list = |name: &str, n: usize| Oids::from(vec![name.to_owned(); n]);
        // Two of the same size, one that several name, one that does not fit at all.
        let lists = [
            list("a", 40),
            list("b", 40),
            list("c", 10),
            list("c", 10),
            list("d", 200),
            list("e", 60),
            list("d", 200),
            list("", 0),
        ];
        let left = |order: &[usize]| {
            let mut held = HeldBack::default();
            let mut left = vec![true; lists.len()];
            for &i in order {
                // A copy of its own, as if it was read.
                let own: Oids = lists[i].to_vec().into();
                let kept = held.add(own, i);
                assert_eq!(kept, lists[i]);
                while let Some(places) = held.drop_longest() {
                    places.into_iter().for_each(|i| left[i] = false);
                }
                assert!(held.bytes <= HELD_BACK_BYTES);
            }
            (left, held.bytes)
        };
        let mut order: Vec<usize> = (0..lists.len()).collect();
        let first = left(&order);
        // 55 bytes a name: 40, 40 and 10 of them, and no room for 60 more.
        assert_eq!(first.1, 90 * 55);
        let expected = [true, true, true, true, false, false, false, true];
        assert_eq!(first.0, expected);
        let mut seed = 1u64;
        for _ in 0..200 {
            for i in (1..order.len()).rev() {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                order.swap(i, (seed >> 33) as usize % (i + 1));
            }
            assert_eq!(left(&order), first, "{order:?}");
        }
    }

    #[test]
    fn all_that_were_built_on_the_same_wait_together() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let waits = built_on(&r, "waits", &some_oids(1), &ai);
        let here = built_on(&r, "here", &[], &ai);
        let on = |names: [&str; 3], deps: &[String]| names.map(|n| built_on(&r, n, deps, &ai));
        let on_both = on(["a", "b", "c"], &[here.clone(), waits.clone()]);
        let above = on(["d", "e", "f"], &on_both[1..2]);
        on(["g", "h", "i"], std::slice::from_ref(&here));
        let mut pending: Vec<String> = [waits].into_iter().chain(on_both).chain(above).collect();
        pending.sort();
        let fold = folded(&r);
        assert_eq!(fold.pending, pending);
        assert_eq!(fold.reduction.tree.len(), 4);
    }

    #[test]
    fn what_many_that_are_settled_lack_is_listed_once_for_each() {
        let r = Repo::new();
        let ai = r.member("ai:a", "proposer");
        let gone = some_oids(700);
        let ops = ["a", "b", "c"].map(|path| built_on(&r, path, &gone, &ai));
        let head = r.checkpoint(&ops.each_ref().map(String::as_str), "h");
        r.store.set_ref("head:other", &head).unwrap();
        let err = fold_view(&r.store, "main", &FoldOptions::default()).unwrap_err();
        let RepoError::Incomplete(absent) = err else {
            panic!("{err}")
        };
        assert_eq!(absent.count, 3 * 700);
        let mut all: Vec<Absent> = Vec::new();
        for op in &ops {
            all.extend(gone.iter().map(|oid| Absent {
                named_by: op.clone(),
                oid: oid.clone(),
            }));
        }
        all.sort();
        assert_eq!(absent.first, all[..Listed::<Absent>::MAX]);
    }

    #[test]
    fn folding_stops_wherever_it_is_told_to() {
        use std::cell::Cell;

        use crate::finalize::common::keypair;

        let r = Repo::new();
        let (ai, ci) = (r.member("ai:a", "proposer"), r.member("ci:x", "proposer"));
        let reviewer = r.member("human:r", "reviewer");
        let parts = r.in_parts(&[&r.blob("one"), &r.blob("two")]);
        let below = r.write_blob("a", &parts, &[], &ai);
        let head = r.risky("b", "ai:a", Some(&ai));
        r.passes(&head, "ci:x", Some(&ci));
        r.protect(&[&below, &head]);
        let outside = r.write_blob("c", &r.blob("c"), &[&below], &keypair());
        r.promote(&outside, "human:r", &reviewer);
        // Without a content, and without what it was built on.
        let gone = r.blob("gone");
        r.write_blob("d", &gone, &[], &ai);
        r.store.delete_object(&gone).unwrap();
        r.write_blob("e", &parts, &[&gone], &ai);

        let asked = Cell::new(0);
        let fold = |times: usize| {
            asked.set(0);
            let stop = || asked.replace(asked.get() + 1) >= times;
            fold_view_until(&r.store, "main", &FoldOptions::default(), &stop)
        };
        let whole = fold(usize::MAX).unwrap();
        assert_eq!(whole.reduction.tree.len(), 3);
        assert_eq!((whole.pending.len(), whole.missing.len()), (2, 1));
        let all = asked.get();
        // For every object that it reads or looks for, and in every step.
        assert_eq!(all, 57);
        for times in 0..all {
            let e = fold(times).unwrap_err();
            assert!(e.is_stopped(), "{times}: {e}");
            assert_eq!(asked.get(), times + 1);
        }
        fold(all).unwrap();
    }
}
