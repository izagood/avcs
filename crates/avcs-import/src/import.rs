use avcs_objects::{
    Actor, ActorKind, Intent, Operation, OperationKind, OperationStatus, Policy, Session,
};
use avcs_reducer::policy::default_policy;
use avcs_repo::{
    Fold, FoldOptions, RepoError, WriteError, Writer, active_policy, fold_view, get_view,
};
use avcs_store::{ObjectStore, StoreError};

use crate::message::is_space;
use crate::{Change, Commit, History, SourceError};

/// How many bytes of contents are kept before they are written.
const MOST_KEPT: usize = 16 << 20;

/// Why a history was not imported, or not to its end. The commits before stay.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// The history could not be read.
    #[error(transparent)]
    Source(SourceError),
    /// The repository could not be read, or not be written.
    #[error(transparent)]
    Write(#[from] WriteError),
}

impl From<RepoError> for ImportError {
    fn from(e: RepoError) -> Self {
        Self::Write(e.into())
    }
}

impl From<StoreError> for ImportError {
    fn from(e: StoreError) -> Self {
        Self::Write(e.into())
    }
}

/// See [`ImportOptions::on_commit`].
pub type OnCommit<'a> = &'a mut dyn FnMut(usize, &str);

/// How to import a history.
#[derive(Default)]
pub struct ImportOptions<'a> {
    /// The line to import it to, if not `main`.
    pub line: Option<&'a str>,
    /// Who made the commits that name nobody. A bot `git-import` if this is left out.
    pub actor: Option<Actor>,
    /// Is told how many commits are done, and the last of them.
    pub on_commit: Option<OnCommit<'a>>,
}

/// What was imported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// How many commits there were, with those that changed nothing.
    pub commits: usize,
    /// How many operations were written.
    pub operations: usize,
    /// How many intents were written: one for each commit that changed something.
    pub intents: usize,
    /// Files that no repository can have with this name, such as those in a `.avcs`. Tell the user.
    pub left_out: Vec<String>,
}

/// Write `history` into the repository of `to`.
///
/// Each commit becomes an intent with a session and an operation for every file it changed, built on
/// what the line was before. They are by `git:<address of the author>`. The purpose is the message and
/// where it comes from.
///
/// Each commit is [flushed](Writer::flush), a large one in parts.
pub fn import_git_history(
    to: &mut Writer,
    history: &mut dyn History,
    mut options: ImportOptions,
) -> Result<Imported, ImportError> {
    let mut done = Imported::default();
    let mut heads = Heads::new(options.line.unwrap_or("main"));
    let nobody = Actor::new(ActorKind::CiBot, "git-import");
    let nobody = options.actor.take().unwrap_or(nobody);
    while let Some(commit) = history.next_commit().map_err(ImportError::Source)? {
        done.commits += 1;
        import(
            to,
            history,
            &commit,
            options.line,
            &nobody,
            &mut heads,
            &mut done,
        )?;
        if let Some(tell) = &mut options.on_commit {
            tell(done.commits, &commit.sha);
        }
    }
    Ok(done)
}

fn import(
    to: &mut Writer,
    history: &mut dyn History,
    commit: &Commit,
    line: Option<&str>,
    nobody: &Actor,
    heads: &mut Heads,
    done: &mut Imported,
) -> Result<(), ImportError> {
    let mut changes = Vec::new();
    for change in &commit.changes {
        match change {
            Change::Write(path) if !Writer::takes_path(path) => {
                if !done.left_out.contains(path) {
                    done.left_out.push(path.clone());
                }
            }
            // It was left out before.
            Change::Delete(path) if !Writer::takes_path(path) => {}
            change => changes.push(change),
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let actor = known(&commit.author.email, &commit.author.name).unwrap_or_else(|| nobody.clone());
    let others = commit.co_authors.iter();
    let others = others.filter_map(|p| known(&p.email, &p.name));
    let others: Vec<Actor> = others.collect();
    let Commit {
        sha,
        author,
        author_date,
        ..
    } = commit;
    let purpose = format!(
        "{}\n\n[git {sha}] {} <{}> {author_date}",
        commit.message.trim_end_matches(is_space),
        author.name,
        author.email,
    );
    let title = match commit.subject.as_str() {
        "" => sha,
        subject => subject,
    };

    let deps = heads.now(to.store())?;
    let intent = to.intent(Intent::new(title, &actor.id))?;
    let session = to.session(Session::new(&intent, actor.clone()))?;
    done.intents += 1;
    let (mut written, mut kept) = (Vec::new(), 0);
    for change in changes {
        let (kind, path, blob) = match change {
            Change::Write(path) => {
                let content = history.read(commit, path).map_err(ImportError::Source)?;
                kept += content.len();
                (OperationKind::PutFile, path, Some(to.blob(&content)?))
            }
            Change::Delete(path) => (OperationKind::DeleteFile, path, None),
        };
        let mut op = Operation::on_file(&session, &intent, actor.clone(), kind, path);
        op.body.blob_oid = blob;
        op.declared_purpose = purpose.clone();
        op.causal_deps = deps.clone().into();
        op.co_authors = Some(others.clone());
        op.line = line.map(str::to_owned);
        written.push(to.operation(op)?);
        done.operations += 1;
        if kept >= MOST_KEPT {
            to.flush()?;
            kept = 0;
        }
    }
    to.flush()?;
    heads.wrote(written);
    Ok(())
}

/// Somebody with an address or a name.
fn known(email: &str, name: &str) -> Option<Actor> {
    let id = [email, name].into_iter().find(|id| !id.is_empty())?;
    Some(Actor::new(ActorKind::Human, format!("git:{id}")))
}

/// What the next commit is built on: the operations of the line that no other was built on.
struct Heads<'a> {
    line: &'a str,
    /// Those that were written last, and how many the repository has with them. They are the heads
    /// as long as nobody else writes.
    last: Option<(Vec<String>, usize)>,
    /// How many there were when the line was folded, if what is written here is sure to be all heads
    /// afterwards.
    counted: Option<usize>,
}

impl<'a> Heads<'a> {
    fn new(line: &'a str) -> Self {
        Self {
            line,
            last: None,
            counted: None,
        }
    }

    fn now(&mut self, store: &ObjectStore) -> Result<Vec<String>, ImportError> {
        // Folding the line for every commit takes longer the more there are.
        let count = store.read_op_log()?.len();
        if let Some((heads, expected)) = self.last.take()
            && count == expected
        {
            self.counted = Some(count);
            return Ok(heads);
        }
        let fold = fold_view(store, self.line, &FoldOptions::default())?;
        self.counted = is_plain(store, self.line, &fold)?.then_some(count);
        Ok(fold.reduction.head_ops)
    }

    fn wrote(&mut self, operations: Vec<String>) {
        let count = self.counted.map(|count| count + operations.len());
        self.last = count.map(|count| (operations, count));
    }
}

/// Whether operations on files that are built on all heads of `line` are sure to be accepted, and so
/// to be its new heads: nobody has to vouch for them, nothing contends with them, the rules are the
/// usual ones, and the view shows all of the line.
fn is_plain(store: &ObjectStore, line: &str, fold: &Fold) -> Result<bool, ImportError> {
    let is_settled = |status: &OperationStatus| {
        matches!(
            status,
            OperationStatus::Accepted | OperationStatus::Superseded
        )
    };
    let usual = default_policy("");
    let policy = active_policy(store)?;
    let is_usual = usual
        == Policy {
            created_at: String::new(),
            oid: None,
            sig: None,
            ..policy
        };
    let query = get_view(store, line)?.query;
    let is_whole = query.line.as_deref().unwrap_or("main") == line
        && query.intent_oids.is_none()
        && query.session_oids.is_none()
        && query.exclude_ops.is_none();
    Ok(!fold.governed
        && is_usual
        && is_whole
        && fold.pending.is_empty()
        && fold.set_aside.is_empty()
        && fold.unmerged.is_empty()
        && fold.reduction.statuses.values().all(is_settled))
}
