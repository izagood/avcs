//! Commands that look at the state of a view.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use avcs_core::Value;
use avcs_reducer::{ConflictOption, keys_of};
use avcs_repo::{Fold, FoldOptions, RepoError, fold_view};
use avcs_store::ObjectStore;
use serde::Serialize;
use serde_json::json;

use crate::Output;
use crate::args::Args;
use crate::commands::{here, text, trunk_of};
use crate::error::CliError;
use crate::open::{open, settle, tell_no_root};

/// What a working tree writes into: the base view, a line or a workspace over the base view.
#[derive(Debug, Default)]
struct Scope {
    line: Option<String>,
    workspace: Option<String>,
}

impl Scope {
    /// That of the git branch of `dir`. A branch other than the trunk is a workspace, unless there
    /// is a line of its name.
    fn of(store: &ObjectStore, dir: &Path) -> Result<Self, CliError> {
        let Some(branch) = branch(dir).filter(|b| b != "HEAD") else {
            return Ok(Self::default());
        };
        if store.get_ref(&format!("line:{branch}"))?.is_some() {
            return Ok(Self {
                line: Some(branch),
                workspace: None,
            });
        }
        let is_trunk = match trunk_of(store)? {
            Some(trunk) => branch == trunk,
            None => branch == "main" || branch == "master",
        };
        Ok(Self {
            line: None,
            workspace: (!is_trunk).then_some(branch),
        })
    }

    fn label(&self) -> String {
        match (&self.workspace, &self.line) {
            (Some(w), _) => format!("workspace {w}"),
            (None, Some(l)) => format!("line {l}"),
            (None, None) => "base view".into(),
        }
    }
}

/// The git branch that is checked out in `dir`, if git knows one.
fn branch(dir: &Path) -> Option<String> {
    let git = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8(git.stdout).ok()?.trim().to_owned();
    (git.status.success() && !name.is_empty()).then_some(name)
}

/// The store here, ready for its views to be folded.
fn ready(output: &mut Output) -> Result<ObjectStore, CliError> {
    let store = open(&here()?)?;
    // Who counts is judged only where there are members. Another implementation writes here too, so
    // the best copy of what they signed has to be found first, each time.
    if store.has_roots() || !store.list_oids(Some("membership"))?.is_empty() {
        let report = settle(&store, output)?;
        let first = &report.unverified.first;
        let revocations = first.iter().filter(|u| u.revocation).count();
        if revocations > 0 {
            output.note(format!(
                "{revocations} revocation(s) here are not confirmed by a trusted root key — run `avcs fsck`"
            ));
        }
    }
    Ok(store)
}

fn fold(
    store: &ObjectStore,
    view: &str,
    workspace: Option<&str>,
    output: &mut Output,
) -> Result<Fold, CliError> {
    let options = FoldOptions {
        workspace: workspace.map(str::to_owned),
        ..FoldOptions::default()
    };
    let fold = match fold_view(store, view, &options) {
        Err(RepoError::NoRoot) => {
            tell_no_root(store, output)?;
            return Err(RepoError::NoRoot.into());
        }
        other => other?,
    };
    tell_left_out(&fold, output);
    Ok(fold)
}

/// Tell about everything that is not in the files although somebody may expect it there.
fn tell_left_out(fold: &Fold, output: &mut Output) {
    let mut tell = |count: usize, what: &str| {
        if count > 0 {
            output.note(format!("{count} {what}"));
        }
    };
    tell(
        fold.unmerged.len(),
        "file(s) have too many concurrent edits to merge and are shown without some of them",
    );
    tell(
        fold.set_aside.len(),
        "operation(s) are left out for that reason and wait for a decision",
    );
    tell(
        fold.pending.len(),
        "operation(s) wait for something that has not arrived — pull again",
    );
    tell(
        fold.unknown.len(),
        "of them have a kind that this version does not know — a newer avcs may show other files",
    );
    tell(
        fold.absent_elsewhere.count,
        "object(s) that the heads of other views need are not here",
    );
    tell(
        fold.malformed.count,
        "malformed object(s) were not taken into account",
    );
    tell(
        fold.weakened.count,
        "operation(s) of the protected head were passed with a key that is revoked now",
    );
    if fold.unchecked.is_some() {
        output.note("whether revoked keys passed something of the protected head is not known: there is too much to look at");
    }
}

/// `avcs status`
pub fn status(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = ready(output)?;
    let mut scope = match args.name(1) {
        Some("main") => Scope::default(),
        Some(view) => Scope {
            line: Some(view.to_owned()),
            workspace: None,
        },
        None => Scope::of(&store, &here()?)?,
    };
    if let Some(workspace) = args.value("--workspace") {
        scope.workspace = Some(workspace.to_owned());
    }
    let view = scope.line.as_deref().unwrap_or("main");
    let fold = fold(&store, view, scope.workspace.as_deref(), output)?;
    let r = &fold.reduction;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for status in r.statuses.values() {
        *counts.entry(word(status)).or_default() += 1;
    }
    output.say(format!("scope: {}", scope.label()));
    output.say(format!("view: {view}"));
    output.say(format!("operations: {}", json!(counts)));
    output.say(format!(
        "files: {}   conflicts: {}   auto-merged: {}",
        r.tree.len(),
        r.conflicts.len(),
        r.auto_decisions.len()
    ));
    output.say(format!("treeHash: {}", r.tree_hash));
    for a in &r.auto_decisions {
        output.say(format!(
            "  ✓ auto @ {}: chose {} (policy {})",
            a.key,
            a.chosen_op.get(..16).unwrap_or(&a.chosen_op),
            a.policy_version
        ));
    }
    if !r.conflicts.is_empty() {
        let of = match (&scope.workspace, view) {
            (Some(w), _) => format!(" --workspace {w}"),
            (None, "main") => String::new(),
            (None, view) => format!(" {view}"),
        };
        output.say(format!("\nrun `avcs conflicts{of}` to review"));
    }
    Ok(())
}

/// `avcs conflicts`
pub fn conflicts(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = ready(output)?;
    let scope = Scope::of(&store, &here()?)?;
    let view = args.name(1).or(scope.line.as_deref()).unwrap_or("main");
    let workspace = args.value("--workspace").or(scope.workspace.as_deref());
    let fold = fold(&store, view, workspace, output)?;
    if let Some(workspace) = workspace {
        output.say(format!("(workspace {workspace} over {view})"));
    }
    if fold.reduction.conflicts.is_empty() {
        output.say("no open conflicts — nothing needs a human.");
        return Ok(());
    }
    for c in &fold.reduction.conflicts {
        output.say(format!("\n● {}  [{}]  @ {}", c.id, word(&c.kind), c.key));
        output.say(format!("  {}", c.reason));
        for o in &c.options {
            let (actor, purpose) = attributed(&store, o);
            let mut tags = String::new();
            for (set, tag) in [(o.blocked, "blocked"), (o.requires_human, "needs-human")] {
                if set {
                    tags.push_str(if tags.is_empty() { ", " } else { "," });
                    tags.push_str(tag);
                }
            }
            output.say(format!("   - {}", o.op_oid));
            output.say(format!(
                "     {actor} :: {purpose}  (score {}{tags})",
                o.score
            ));
        }
        if let Some(op) = &c.recommended_op {
            output.say(format!("  → recommended: {op}"));
        }
        output.say(format!(
            "  decide: avcs decide {} --choose <op-oid> --reason \"…\"",
            c.id
        ));
    }
    Ok(())
}

/// Who made the option and what for. A conflict of overlapping edits does not say, but the
/// operation does.
fn attributed(store: &ObjectStore, option: &ConflictOption) -> (String, String) {
    let told = (option.actor.clone(), option.purpose.clone());
    if !option.actor.is_empty() {
        return told;
    }
    // The oid is still there to decide by, so an operation that cannot be read is no reason to stop.
    let Ok(op) = store.get(&option.op_oid) else {
        return told;
    };
    let actor = op.get("actor").and_then(|a| a.str_field("id"));
    let purpose = Some(text(&op, "declaredPurpose")).filter(|p| !p.is_empty());
    (
        actor.map_or(told.0, str::to_owned),
        purpose.map_or(told.1, str::to_owned),
    )
}

/// `avcs materialize`
pub fn materialize(args: &Args, output: &mut Output) -> Result<(), CliError> {
    if args.has("--out") {
        return Err(CliError::told(
            "`avcs materialize --out` is not in the Rust version yet",
        ));
    }
    let store = ready(output)?;
    let fold = fold(&store, args.name(1).unwrap_or("main"), None, output)?;
    for path in in_order(fold.reduction.tree.keys()) {
        output.say(path);
    }
    Ok(())
}

/// `avcs diff`
pub fn diff(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = ready(output)?;
    let a = fold(&store, args.word(1).unwrap_or("main"), None, output)?;
    let b = fold(&store, args.word(2).unwrap_or("main"), None, output)?;
    let (a, b) = (a.reduction.tree, b.reduction.tree);
    let added = b.keys().filter(|p| !a.contains_key(*p));
    let removed = a.keys().filter(|p| !b.contains_key(*p));
    let modified = b
        .iter()
        .filter(|(p, oid)| a.get(*p).is_some_and(|was| was != *oid))
        .map(|(p, _)| p);
    let mut lines = Vec::new();
    lines.extend(in_order(added).into_iter().map(|p| format!("+ {p}")));
    lines.extend(in_order(removed).into_iter().map(|p| format!("- {p}")));
    lines.extend(in_order(modified).into_iter().map(|p| format!("~ {p}")));
    if lines.is_empty() {
        output.say("(no differences)");
    }
    for line in lines {
        output.say(line);
    }
    Ok(())
}

/// `avcs metrics`
pub fn metrics(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = ready(output)?;
    let start = Instant::now();
    fold(&store, args.word(1).unwrap_or("main"), None, output)?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let all = json!({
        "counters": { "materialize.calls": 1 },
        "timings": { "reduce.ms": { "count": 1, "totalMs": ms, "maxMs": ms, "avgMs": ms } },
    });
    output.say(format!("{all:#}"));
    Ok(())
}

/// `avcs reindex`
pub fn reindex(output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    tell_no_root(&store, output)?;
    // This completes the logs as well.
    settle(&store, output)?;
    let mut entries = Vec::new();
    let (mut ops, mut unknown) = (0, 0);
    for op in store.list(Some("operation"))? {
        let op: Value = op?;
        let oid = text(&op, "oid").to_owned();
        ops += 1;
        match op.to_typed().map(|op| keys_of(&op)) {
            Ok(Ok(keys)) => entries.extend(keys.into_iter().map(|k| (k, oid.clone()))),
            _ => unknown += 1,
        }
    }
    let old = store.root().join("indexes");
    match std::fs::remove_dir_all(&old) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(CliError::at(old)(e)),
        _ => {}
    }
    store.append_entity_index_many(&entries)?;
    if unknown > 0 {
        output.note(format!(
            "{unknown} operation(s) that this version does not know are not in the index"
        ));
    }
    output.say(format!(
        "reindexed {ops} operation(s) into the entity index"
    ));
    Ok(())
}

/// The word that stands for a unit variant in objects.
fn word(variant: &impl Serialize) -> String {
    match json!(variant) {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    }
}

/// In the order that JavaScript sorts text, by UTF-16 units.
fn in_order<'p>(paths: impl Iterator<Item = &'p String>) -> Vec<&'p String> {
    let mut paths: Vec<_> = paths.collect();
    paths.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    paths
}
