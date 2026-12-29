//! One function for each command.

use std::collections::HashMap;
use std::env::current_dir;
use std::path::{Path, PathBuf};

use avcs_core::Value;
use avcs_hub::apply_due;
use avcs_repo::{remove_unused, remove_unused_caches};
use avcs_store::{FsckReport, Listed, ObjectStore, Unverified, is_repo};
use serde_json::Value as Json;

use crate::Output;
use crate::args::Args;
use crate::error::CliError;
use crate::govern;
use crate::hub;
use crate::land;
use crate::open::{
    LEFT_BEHIND, open, open_to_write, settle, settle_and_tell, tell_no_root, tell_redactions,
    tell_unverified,
};
use crate::roots::{Root, Roots, is_inside, read_key};
use crate::{
    approve, bundle, decide, history, hooks, keys, mcp, members, setup, sync, views, workspace,
    worktree,
};

const HELP: &str = "\
avcs <command>

  init [dir] [--mode m]       create a repo (--mode sidecar|committed, default sidecar)
  config [user.name|user.email|actor] [value] [--unset]  author identity (git-style; name/email are attribution, not identity)
  status [view]               operation/conflict summary
  key provision <actor-id> | key import <src> [--force] | key ls | key show <actor-id>
                              machine-level signing identity (~/.avcs/private; decisions, hub writes)
  conflicts [view] [--workspace w]  list decisions a human owes (defaults to this branch's scope)
  decide <conflict-id> [--choose <op-oid>] [--reason r] [--as <id>] [--policy p]
                              record a signed decision that settles a conflict (omit --choose to see the options)
  root add <key-file> | root ls | root rm <fingerprint> [--force]
                              root keys this device trusts for this repo (they decide who is an admin)
  root new <file>             make a root key, in a file outside of the repo
  member ls | member add <actor-id> --role r --root-key <file> [--public-key <file>]
         | member revoke <actor-id | fingerprint> --root-key <file>
         | member resign [<oid>...] --root-key <file>
                              who may do what here (reader, proposer, reviewer, maintainer, admin); signed by a root key
  pack                        fold loose objects into a packfile (blobs stay loose)
  gc [--dry-run]              remove contents that nothing here names
  compact [view]              nothing to do in this version (history is always folded whole)
  reindex                     rebuild the entity index (after a git pull of .avcs objects)
  fsck [--rebuild]            verify object integrity + op-log; --rebuild repairs the log
  head [view]                 show the protected head
  lines                       list lineage lines (Phase 8)
  trunk [<branch>]            show/set the branch that carries the base view (docs/20)
  blame <path | entityKey> [--line l]  who owns an entity and why
  bundle <out-file> | unbundle <bundle-file>  back up a repo to a file / take one in
  diff <viewA> <viewB>        added/removed/modified paths
  log                         operation history
  materialize [view] [--out d]  list the files of a view, or write them into a directory of their own
  checkout [view] [--at <checkpoint>] [--force]
                              write a view's files here (--force also over uncommitted changes)
  commit -m <msg> [--author <id>] [--line <l>] [--intent <oid>] [--allow-mass-delete]
                              record what was changed here as operations
  import <dir> [-m msg] [--author id]
                              record the files of another directory in the base view
  undo [--last | <op-oid>…] [--line <l>] [--reason r] [--author <id>]
                              leave operations out of a view again, before they are pushed
  workspace project <name> [--out <dir>] [--view <v>] [--force] | land <name> | list
                              write a workspace over its base into a directory, or let it join the base for good
  git-sync -m <msg> [--commit] [--author <id>] [--line <l>] [--intent <oid>] [--no-add]
                              commit what was changed here, freeze it, and stage it for git
  verify-git [<sha>]          check a git commit against the checkpoint it was made of
  git-mode [sidecar|committed]  show/set whether git carries the history
  install-hooks [--force]     let `git commit` and `git merge` run avcs
  remote add <name> <url> [--auto-sync] [--freshness-ms n] | remote rm <name> | remote ls
                              the hubs that this repo syncs with, by name
  sync [remote] [--as <id>]   pull from a remote (default origin), then push to it
  sync --watch [remote]       go on doing so whenever the hub has news, until Ctrl-C
  pull <hub-url | dir> [--as <id>]
                              get the objects that a hub, or another repo here, has
  push <hub-url> [--as <id>]  send a hub the objects it lacks (private operations stay)
  clone <hub-url> [dir] [--at <checkpoint>] [--as <id>] [--key <repo-dir|key-file>]
                              get a repo from a hub and write its files
  submit [--view <v>] [-m <summary>] [--as <id>] [--remote <name|url>]
                              send a checkpoint of a view to the hub, which joins it with the head there
  land [--view <v>] [-m <summary>] [--as <id>] [--remote <name|url>] [--workspace <name>] [--max-attempts <n>]
                              sync, make a checkpoint and have it become the head, or tell what has to be decided
  worktree attach [--to <dir>] | detach | status
                              use the store of another working tree here
  checkpoint <view> [-m msg]  freeze a verified state
  approve <checkpoint> [--view v] [--replaces <head>] [--as <id>] [--reason r] [--request-changes]
                              show what a checkpoint changes in the protected head; with --replaces, sign an approval
  protection [--view v]       show the rules by which the head of a view moves
  protection set [--view v] [--approvals n] [--owner-approval yes|no] [--checks <kind>,…|none]
      [--finalize-role maintainer|admin] [--signed-ops yes|no] [--up-to-date yes|no] [--force-push yes|no]
      [--bound-evidence yes|no] [--evidence-mode fresh|carry-disjoint|carry-always]
      [--carry-approvals yes|no] [--reserve-ttl-ms n|default] [--as <id>]
                              change those rules (admin); what is not named stays as it is
  promote [<op-oid>…] [--as <id>] [--reason r]
                              list the operations that do not count, or let some of them count (reviewer)
  redact <blob-oid | op-oid> [--reason r] [--seen <name>] [--as <id>]
                              show what evicting a content is about; with --seen, evict it for good (admin)
  release [view] [-m msg]     cut a verified release with a list of its files
  metrics [view]              fold a view and print how long it took
  show <oid>                  dump an object
  mcp [--profile core]        serve the MCP tools for agents over stdio
  mcp install [-s scope] [--repo dir]  register the server with Claude Code
  version | --version | -v    print the avcs version
  help | --help | -h          show this help
";

/// Commands of the reference that this version does not have yet.
const MISSING: [&str; 1] = ["serve"];

/// Run the command that `args` name.
pub fn run(args: &Args, output: &mut Output) -> Result<(), CliError> {
    match args.command() {
        Some("version") => output.say(format!("avcs {}", env!("CARGO_PKG_VERSION"))),
        Some("init") => setup::init(args, output)?,
        Some("config") => setup::config(args, output)?,
        Some("key") => keys::key(args, output)?,
        Some("decide") => decide::decide(args, output)?,
        Some("checkpoint") => decide::checkpoint(args, output)?,
        Some("root") => root(args, output)?,
        Some("approve") => approve::approve(args, output)?,
        Some("member") => members::member(args, output)?,
        Some("protection") => govern::protection(args, output)?,
        Some("promote") => govern::promote(args, output)?,
        Some("redact") => govern::redact(args, output)?,
        Some("mcp") => mcp::mcp(args, output)?,
        Some("pack") => pack(output)?,
        Some("compact") => compact(args, output)?,
        Some("fsck") => fsck(args, output)?,
        Some("head") => head(args, output)?,
        Some("lines") => lines(output)?,
        Some("trunk") => trunk(args, output)?,
        Some("log") => log(output)?,
        Some("show") => show(args, output)?,
        Some("status") => views::status(args, output)?,
        Some("conflicts") => views::conflicts(args, output)?,
        Some("materialize") => views::materialize(args, output)?,
        Some("checkout") => worktree::checkout(args, output)?,
        Some("commit") => worktree::commit(args, output)?,
        Some("import") => worktree::import(args, output)?,
        Some("pull") => hub::pull(args, output)?,
        Some("push") => hub::push(args, output)?,
        Some("clone") => hub::clone(args, output)?,
        Some("remote") => hub::remote(args, output)?,
        Some("sync") => hub::sync(args, output)?,
        Some("submit") => land::submit(args, output)?,
        Some("land") => land::land(args, output)?,
        Some("gc") => gc(args, output)?,
        Some("shared") => workspace::shared(args, output)?,
        Some("undo") => workspace::undo(args, output)?,
        Some("workspace") => workspace::workspace(args, output)?,
        Some("worktree") => workspace::worktree(args, output)?,
        Some("diff") => views::diff(args, output)?,
        Some("metrics") => views::metrics(args, output)?,
        Some("reindex") => views::reindex(output)?,
        Some("blame") => history::blame(args, output)?,
        Some("release") => history::release(args, output)?,
        Some("bundle") => bundle::bundle(args, output)?,
        Some("unbundle") => bundle::unbundle(args, output)?,
        Some("git-mode") => sync::git_mode(args, output)?,
        Some("git-sync") => sync::git_sync(args, output)?,
        Some("verify-git") => sync::verify_git(args, output)?,
        Some("install-hooks") => hooks::install_hooks(args, output)?,
        Some("git-hook") => hooks::git_hook(args, output)?,
        Some(c) if MISSING.contains(&c) => {
            return Err(CliError::told(format!(
                "`avcs {c}` is not in the Rust version yet"
            )));
        }
        other => {
            output.lines(HELP);
            output.failed = other.is_some_and(|c| c != "help");
        }
    }
    Ok(())
}

/// The directory the command runs in.
pub fn here() -> Result<PathBuf, CliError> {
    current_dir().map_err(CliError::at("."))
}

fn root(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    if !is_repo(&dir) {
        return Err(CliError::NoRepo(dir));
    }
    let store = ObjectStore::new(&dir);
    let roots = Roots::of(&store)?;
    match args.word(1) {
        Some("add") => {
            let file = args
                .name(2)
                .ok_or_else(|| CliError::told("usage: avcs root add <key-file>"))?;
            root_add(store, &roots, Path::new(file), output)
        }
        Some("new") => {
            let file = args
                .name(2)
                .ok_or_else(|| CliError::told("usage: avcs root new <file>"))?;
            members::new_root(&store, Path::new(file), output)
        }
        Some("rm") => {
            let which = args
                .name(2)
                .ok_or_else(|| CliError::told("usage: avcs root rm <fingerprint> [--force]"))?;
            root_rm(store, &roots, which, args.has("--force"), output)
        }
        Some("ls") | None => {
            let found = roots.list()?;
            output.say(format!(
                "root keys trusted for this repo ({}):",
                found.len()
            ));
            for r in &found {
                output.say(format!("  {}", r.fingerprint()));
            }
            tell_no_root(&store.with_roots(keys(&found)), output)
        }
        Some(other) => Err(CliError::told(format!(
            "unknown root subcommand: {other} — use `avcs root new <file>`, `avcs root add <key-file>`, `avcs root ls` or `avcs root rm <fingerprint>`"
        ))),
    }
}

fn keys(roots: &[Root]) -> Vec<avcs_core::identity::PublicKey> {
    roots.iter().map(|r| r.0).collect()
}

fn root_add(
    store: ObjectStore,
    roots: &Roots,
    file: &Path,
    output: &mut Output,
) -> Result<(), CliError> {
    // What is in the store may be from a peer, who must not pick the roots.
    if is_inside(file, store.root())? {
        return Err(CliError::told(
            "that file is inside the store, where a peer may have put it — get the root key from \
             whoever runs the repo",
        ));
    }
    let root = read_key(file)?;
    let added = roots.add(&root)?;
    output.say(format!(
        "{} root key {}",
        if added {
            "trusting"
        } else {
            "already trusting"
        },
        root.fingerprint()
    ));
    if added {
        output.say(
            "  check this fingerprint with whoever runs the repo: this key decides who is an admin",
        );
    }
    // Which copies count depends on the roots, so everything is looked at again.
    let store = store.with_roots(keys(&roots.list()?));
    let report = settle(&store, "the root key is trusted nevertheless", output)?;
    tell_unverified(&report, output);
    tell_redactions(&store, output)
}

fn root_rm(
    store: ObjectStore,
    roots: &Roots,
    which: &str,
    force: bool,
    output: &mut Output,
) -> Result<(), CliError> {
    let which = which.to_ascii_lowercase();
    let all = roots.list()?;
    let (gone, left): (Vec<Root>, Vec<Root>) = all
        .into_iter()
        .partition(|r| r.fingerprint().starts_with(&which));
    let root = match gone.as_slice() {
        [one] => *one,
        [] => return Err(CliError::told(format!("no trusted root key {which}"))),
        _ => {
            return Err(CliError::told(format!(
                "{which} fits several root keys — give more of the fingerprint"
            )));
        }
    };
    let store = store.with_roots(keys(&left));
    // Without any root nobody is an admin, so there is nothing that a revoked key could do.
    if !force && !left.is_empty() {
        let all: Vec<Root> = left.iter().copied().chain([root]).collect();
        let before = revocations(
            &ObjectStore::new(here()?)
                .with_roots(keys(&all))
                .fsck(false)?,
        );
        let after = revocations(&store.fsck(false)?);
        // The list is cut short, so more than that cannot be told apart.
        if after > before || after >= Listed::<Unverified>::MAX {
            return Err(CliError::told(format!(
                "{} revocation(s) are confirmed by this root key only, and the keys they name could \
                 be used again. Have another trusted root sign them again first with \
                 `avcs member resign --root-key <file>`, or use --force",
                (after - before).max(1)
            )));
        }
    }
    roots.remove(&root)?;
    output.say(format!(
        "no longer trusting root key {}",
        root.fingerprint()
    ));
    let report = settle(&store, "the root key was removed nevertheless", output)?;
    tell_unverified(&report, output);
    tell_redactions(&store, output)?;
    tell_no_root(&store, output)
}

/// How many revocations no root confirms, as far as they are listed.
fn revocations(report: &FsckReport) -> usize {
    let first = &report.unverified.first;
    first.iter().filter(|u| u.revocation).count()
}

fn pack(output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    tell_no_root(&store, output)?;
    settle_and_tell(&store, "nothing was packed", output)?;
    let packed = store.pack()?;
    output.say(format!(
        "packed {packed} loose object(s) into a packfile (blobs left loose)"
    ));
    Ok(())
}

fn gc(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let nothing = "nothing was removed";
    let store = open_to_write(&here()?, nothing, output)?;
    let is_dry = args.has("--dry-run");
    let unused = remove_unused(&store, LEFT_BEHIND, is_dry)?;
    let verb = if is_dry { "would collect" } else { "collected" };
    // Operations are never removed here.
    output.say(format!(
        "{verb} {} orphan blob(s), 0 expired quarantine op(s)",
        unused.blobs.len()
    ));
    if args.has("--shared") {
        let caches = remove_unused_caches(&store, is_dry)?;
        let names = match caches.is_empty() {
            true => String::new(),
            false => format!(": {}", caches.join(", ")),
        };
        output.say(format!("{verb} {} shared cache(s){names}", caches.len()));
    }
    if unused.recent > 0 {
        output.note(format!(
            "{} orphan blob(s) are less than an hour old and stay, as somebody may be about to use them",
            unused.recent
        ));
    }
    Ok(())
}

fn compact(args: &Args, output: &mut Output) -> Result<(), CliError> {
    open(&here()?)?;
    let view = args.name(1).unwrap_or("main");
    output.say(format!(
        "nothing to compact in {view}: this version always folds the whole history and keeps no snapshot"
    ));
    Ok(())
}

fn fsck(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    if !is_repo(&dir) {
        return Err(CliError::told("not an AVCS repo (no .avcs here)"));
    }
    let store = open(&dir)?;
    let rebuild = args.has("--rebuild");
    let r = store.fsck(rebuild)?;
    output.say(format!("checked {} object(s)", r.objects_checked));
    if !r.corrupt.is_empty() {
        output.part(format!("✗ {} corrupt object(s):", r.corrupt.len()));
        for c in &r.corrupt {
            output.say(format!("   {}  — {}", c.oid, c.reason));
        }
    }
    if !r.lost.is_empty() {
        output.part(format!(
            "✗ {} object(s) that may have lost their signature:",
            r.lost.count
        ));
        for oid in &r.lost.first {
            output.say(format!("   {oid}"));
        }
    }
    if !r.outranked.is_empty() {
        output.part(format!(
            "✗ {} object(s) with a better copy in a pack (`avcs pack` chooses it)",
            r.outranked.len()
        ));
    }
    let missing = r.ops_missing_from_log.len();
    if missing > 0 {
        output.part(format!(
            "{} op-log drift: {missing} operation(s) missing from the log{}",
            if rebuild { "↻ repaired" } else { "✗" },
            if rebuild {
                ""
            } else {
                " (run `avcs fsck --rebuild`)"
            }
        ));
    }
    if !r.objects_missing_from_log.is_empty() {
        output.part(format!(
            "ℹ {} object(s) {} the object log",
            r.objects_missing_from_log.len(),
            if rebuild { "added to" } else { "missing from" }
        ));
    }
    if !r.log_entries_missing_object.is_empty() {
        output.part(format!(
            "ℹ {} op-log entr(y/ies) without an object (GC'd or lost)",
            r.log_entries_missing_object.len()
        ));
    }
    if !r.foreign.is_empty() {
        output.part(format!(
            "ℹ {} record(s) or file(s) that this version does not handle",
            r.foreign.count
        ));
    }
    if r.rebuilt.is_some() {
        output.say(format!(
            "   op-log rebuilt → {} entr(y/ies)",
            store.read_op_log()?.len()
        ));
    }
    if !r.refused.is_empty() {
        output.part(format!(
            "✗ {} record(s) that are not right or cannot be checked, so they count as not there:",
            r.refused.count
        ));
        for c in &r.refused.first {
            output.say(format!("   {}  — {}", c.oid, c.reason));
        }
        output.say("   pull from the hub to get them again");
        output.failed = true;
    }
    tell_unverified(&r, output);
    let sound = !r.is_damaged() && r.outranked.is_empty();
    output.part(match (sound, missing) {
        (true, 0) => "✓ healthy",
        (true, _) if rebuild => "✓ repaired",
        _ => "✗ problems found",
    });
    output.failed |= !sound || (missing > 0 && !rebuild);
    tell_no_root(&store, output)
}

fn head(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    let view = args.word(1).unwrap_or("main");
    let head = store.get_ref(&format!("head:{view}"))?;
    output.say(format!(
        "{view}: {}",
        head.as_deref().unwrap_or("(not finalized)")
    ));
    Ok(())
}

fn lines(output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    output.say("main  (root)");
    for line in store.list(Some("line"))? {
        let line = line?;
        let fork = line.str_field("forkCheckpointOid").map(short);
        output.say(format!(
            "{}  ← forked from {} @ {}",
            text(&line, "name"),
            text(&line, "baseLine"),
            fork.unwrap_or("undefined")
        ));
    }
    Ok(())
}

/// The branch that is set as the trunk. Settings that cannot be read count as none.
pub fn trunk_of(store: &ObjectStore) -> Result<Option<String>, CliError> {
    let config = setup::config_of(store)?;
    let set = config.get("trunk").and_then(Json::as_str);
    Ok(set.filter(|t| !t.is_empty()).map(str::to_owned))
}

fn trunk(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let store = open(&here()?)?;
    if let Some(branch) = args.name(1) {
        setup::set_config(&store, "trunk", Some(branch))?;
        output.say(format!("trunk set to: {branch}"));
        return Ok(());
    }
    let set = trunk_of(&store)?;
    output.say(format!("trunk: {}", set.as_deref().unwrap_or("main")));
    if set.is_none() {
        output.say("  (not configured — main and master both count as trunk, as before `avcs trunk` existed)");
    }
    output.say("  every other branch maps to a workspace of the same name; `git merge` into trunk lands it");
    Ok(())
}

fn log(output: &mut Output) -> Result<(), CliError> {
    // Like the reference, an empty history where there is no store.
    let store = ObjectStore::new(here()?);
    let mut undone: HashMap<String, String> = HashMap::new();
    for undo in store.list(Some("undo"))? {
        let undo = undo?;
        let (Some(oid), Some(Value::Arr(ops))) = (undo.str_field("oid"), undo.get("ops")) else {
            continue;
        };
        for op in ops.iter().filter_map(Value::as_str) {
            undone.insert(op.to_owned(), oid.to_owned());
        }
    }
    let mut ops = Vec::new();
    for oid in store.list_oids(Some("operation"))? {
        let op = store.get(&oid)?;
        let lamport = op.get("lamport").and_then(Value::as_int).unwrap_or(0);
        let inner = |object: &str, field: &str| {
            let object = op.get(object);
            object.map_or("", |o| text(o, field)).to_owned()
        };
        let mark = undone
            .get(&oid)
            .map(|u| format!("  (undone by {}…)", short(u)))
            .unwrap_or_default();
        let what = format!(
            "[{lamport:03}] {}  {} {}:{}{mark}",
            inner("actor", "id"),
            inner("body", "kind"),
            inner("target", "entityKind"),
            inner("target", "entityId"),
        );
        let purpose = format!("        {}", text(&op, "declaredPurpose"));
        ops.push((lamport, oid, what, purpose));
    }
    // The oid makes the order the same on every machine.
    ops.sort_unstable_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    for (.., what, purpose) in ops {
        output.say(what);
        output.say(purpose);
    }
    Ok(())
}

fn show(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let oid = args
        .word(1)
        .filter(|w| !w.is_empty())
        .ok_or_else(|| CliError::told("usage: avcs show <oid>"))?;
    let dir = here()?;
    let store = match is_repo(&dir) {
        true => open(&dir)?,
        false => ObjectStore::new(dir),
    };
    apply_due(&store)?;
    let object = store.get(oid)?;
    let json =
        serde_json::to_string_pretty(&object).map_err(|e| CliError::told(format!("{oid}: {e}")))?;
    output.lines(&json);
    Ok(())
}

/// The text in `field`, or nothing.
pub fn text<'v>(object: &'v Value, field: &str) -> &'v str {
    object.str_field(field).unwrap_or_default()
}

/// The start of an oid, enough for a person to tell it by.
fn short(oid: &str) -> &str {
    oid.get(..16).unwrap_or(oid)
}
