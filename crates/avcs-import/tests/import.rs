//! Importing from commits that are made up, and from git.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use avcs_import::{
    Change, Commit, GitCli, GitError, GitTarget, History, ImportOptions, Imported, Person,
    SourceError, import_git_history,
};
use avcs_objects::{Actor, ActorKind, Operation, OperationKind, Session};
use avcs_repo::{Fold, FoldOptions, Writer, export, fold_view};
use avcs_store::ObjectStore;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("avcs-import-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn store(&self) -> ObjectStore {
        let store = ObjectStore::new(&self.0);
        store.init().unwrap();
        Writer::new(&store).defaults().unwrap();
        store
    }

    fn git(&self, args: &[&str]) -> String {
        let who = [
            "-c",
            "user.name=Imp Orter",
            "-c",
            "user.email=imp@example.com",
        ];
        let mut git = Command::new("git");
        let done = git
            .arg("-C")
            .arg(&self.0)
            .args(who)
            .args(args)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        String::from_utf8(done.stdout).unwrap()
    }

    fn commit(&self, files: &[(&str, &[u8])], message: &str) {
        for (path, content) in files {
            let full = self.0.join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, content).unwrap();
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "--allow-empty", "-m", message]);
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Is called with the path of every file that is read.
type Meanwhile = Box<dyn FnMut(&str)>;

/// Commits with files that have their path and the number of the commit in them.
#[derive(Default)]
struct Made {
    commits: std::collections::VecDeque<Commit>,
    meanwhile: Option<Meanwhile>,
}

impl History for Made {
    fn next_commit(&mut self) -> Result<Option<Commit>, SourceError> {
        Ok(self.commits.pop_front())
    }

    fn read(&mut self, commit: &Commit, path: &str) -> Result<Vec<u8>, SourceError> {
        if let Some(meanwhile) = &mut self.meanwhile {
            meanwhile(path);
        }
        match path {
            "broken" => Err("cannot be read".into()),
            _ => Ok(format!("{path} {}\n", commit.sha).into()),
        }
    }
}

fn made(commits: &[(&str, &[Change])]) -> Made {
    let commits = commits.iter().map(|(sha, changes)| Commit {
        sha: (*sha).to_owned(),
        subject: format!("do {sha}"),
        message: format!("do {sha}\n\nbody\n"),
        author: Person {
            name: "Pure".into(),
            email: "pure@example.com".into(),
        },
        author_date: "2026-01-01T00:00:00Z".into(),
        co_authors: Vec::new(),
        changes: changes.to_vec(),
    });
    Made {
        commits: commits.collect(),
        meanwhile: None,
    }
}

fn put(path: &str) -> Change {
    Change::Write(path.to_owned())
}

fn delete(path: &str) -> Change {
    Change::Delete(path.to_owned())
}

fn import(store: &ObjectStore, history: &mut dyn History) -> Imported {
    import_git_history(&mut Writer::new(store), history, ImportOptions::default()).unwrap()
}

fn fold(store: &ObjectStore) -> Fold {
    fold_view(store, "main", &FoldOptions::default()).unwrap()
}

fn paths(store: &ObjectStore) -> Vec<String> {
    fold(store).reduction.tree.into_keys().collect()
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(at) = left.pop() {
        for entry in fs::read_dir(at).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(dir).unwrap().to_str().unwrap().to_owned();
            if [".git", ".avcs-workspace"].contains(&name.as_str()) {
                continue;
            }
            match path.is_dir() {
                true => left.push(path),
                false => {
                    found.insert(name, fs::read(path).unwrap());
                }
            }
        }
    }
    found
}

#[test]
fn a_history_needs_no_git() {
    let dir = Dir::new();
    let store = dir.store();
    let mut history = made(&[
        ("a", &[put("x.ts")]),
        ("b", &[]),
        ("c", &[delete("x.ts"), put("y.ts")]),
    ]);
    let mut seen = Vec::new();
    let mut tell = |n: usize, sha: &str| seen.push(format!("{n}{sha}"));
    let options = ImportOptions {
        on_commit: Some(&mut tell),
        ..Default::default()
    };
    let done = import_git_history(&mut Writer::new(&store), &mut history, options).unwrap();
    let left_out = Vec::new();
    assert_eq!(
        done,
        Imported {
            commits: 3,
            operations: 3,
            intents: 2,
            left_out
        }
    );
    assert_eq!(seen, ["1a", "2b", "3c"]);
    assert_eq!(paths(&store), ["y.ts"]);
}

#[test]
fn a_git_repository_becomes_its_files_and_who_made_them() {
    let (git, dir, out) = (Dir::new(), Dir::new(), Dir::new());
    let store = dir.store();
    let bytes: Vec<u8> = (0..=255).collect();
    git.git(&["init", "-q", "-b", "main"]);
    git.commit(
        &[("a.txt", b"one\n"), ("docs/b.md", b"# b\n")],
        "add a and b",
    );
    git.commit(&[("a.txt", b"one\ntwo\n"), ("bin.dat", &bytes)], "grow a");
    fs::remove_file(git.0.join("docs/b.md")).unwrap();
    git.commit(
        &[],
        "drop b\n\nCo-authored-by: Pair Person <pair@example.com>",
    );
    git.git(&["checkout", "-q", "-b", "feature"]);
    git.commit(&[("f.txt", b"from feature\n")], "feature file");
    git.git(&["checkout", "-q", "main"]);
    git.git(&["merge", "-q", "--no-ff", "-m", "merge feature", "feature"]);

    let mut history = GitCli::open(&GitTarget::Dir(git.0.clone()), None, None).unwrap();
    let done = import(&store, &mut history);
    // The commit of the branch is a part of the merge.
    assert_eq!((done.commits, done.intents, done.operations), (4, 4, 6));
    let written = out.0.join("files");
    export(&store, &written, &fold(&store).reduction).unwrap();
    assert_eq!(files(&written), files(&git.0));

    let last = store
        .read_entity_index("file:docs/b.md")
        .unwrap()
        .pop()
        .unwrap();
    let op = store.get(&last).unwrap();
    let op: Operation = serde_json::from_value((&op).into()).unwrap();
    assert_eq!(op.body.kind, OperationKind::DeleteFile);
    assert_eq!(op.actor.id, "git:imp@example.com");
    assert!(
        op.declared_purpose.contains("\n\n[git "),
        "{}",
        op.declared_purpose
    );
    let pair = Actor::new(ActorKind::Human, "git:pair@example.com");
    assert_eq!(op.co_authors, Some(vec![pair]));
}

#[test]
fn a_bundle_is_cloned_and_the_clone_removed() {
    let (git, dir, bundle) = (Dir::new(), Dir::new(), Dir::new());
    let store = dir.store();
    git.git(&["init", "-q", "-b", "main"]);
    git.commit(&[("a", b"1")], "one");
    git.commit(&[("a", b"2")], "two");
    let file = bundle.0.join("src.bundle");
    git.git(&["bundle", "create", "-q", file.to_str().unwrap(), "--all"]);
    let target = GitTarget::guess(file.to_str().unwrap());
    let mut history = GitCli::open(&target, Some("main"), Some(GitCli::TIMEOUT)).unwrap();
    assert_eq!(import(&store, &mut history).commits, 2);
}

#[test]
fn what_others_write_meanwhile_is_built_on() {
    let dir = Dir::new();
    let store = dir.store();
    let mut history = made(&[("a", &[put("a")]), ("b", &[put("b")]), ("c", &[put("c")])]);
    let other = ObjectStore::new(&dir.0);
    history.meanwhile = Some(Box::new(move |path| {
        if path == "b" {
            let mut to = Writer::new(&other);
            let blob = to.blob(b"other").unwrap();
            let who = Actor::new(ActorKind::Human, "other");
            let session = to.session(Session::new("i", who.clone())).unwrap();
            let mut op = Operation::on_file(session, "i", who, OperationKind::PutFile, "o");
            op.body.blob_oid = Some(blob);
            to.operation(op).unwrap();
            to.flush().unwrap();
        }
    }));
    import(&store, &mut history);
    let fold = fold(&store).reduction;
    // The last commit has seen both, so nothing else is a head.
    assert_eq!(fold.head_ops, store.read_entity_index("file:c").unwrap());
    assert_eq!(fold.tree.len(), 4);
}

#[test]
fn commits_before_the_one_that_fails_stay() {
    let dir = Dir::new();
    let store = dir.store();
    let mut history = made(&[("a", &[put("a")]), ("b", &[put("b"), put("broken")])]);
    let mut to = Writer::new(&store);
    let failed = import_git_history(&mut to, &mut history, ImportOptions::default());
    assert_eq!(failed.unwrap_err().to_string(), "cannot be read");
    assert_eq!(paths(&store), ["a"]);
    assert_eq!(store.list_oids(Some("intent")).unwrap().len(), 1);
}

#[test]
fn files_that_no_repository_can_have_are_left_out_and_told() {
    let dir = Dir::new();
    let store = dir.store();
    let mut history = made(&[
        ("a", &[put(".avcs/HEAD"), put("a")]),
        ("b", &[put(".avcs/HEAD")]),
        ("c", &[delete(".avcs/HEAD"), put("c")]),
    ]);
    let done = import(&store, &mut history);
    assert_eq!((done.commits, done.intents, done.operations), (3, 2, 2));
    assert_eq!(done.left_out, [".avcs/HEAD"]);
    assert_eq!(paths(&store), ["a", "c"]);
}

#[test]
fn nothing_is_taken_for_an_option_of_git() {
    let options = [
        (GitTarget::Dir("--upload-pack=x".into()), None),
        (GitTarget::Url("--upload-pack=x".into()), None),
        (GitTarget::Bundle("-x.bundle".into()), None),
        (GitTarget::Dir(".".into()), Some("--output=x")),
    ];
    for (target, reference) in options {
        let got = GitCli::open(&target, reference, None);
        assert!(matches!(got, Err(GitError::Option { .. })), "{target:?}");
    }
}

/// Answer every request to a new port with `answer`, or not at all. Returns the port, and how many
/// requests there were.
fn serve(answer: Option<String>) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let (port, count) = (
        listener.local_addr().unwrap().port(),
        Arc::new(AtomicUsize::new(0)),
    );
    let counted = count.clone();
    thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            counted.fetch_add(1, Ordering::SeqCst);
            if let Some(answer) = &answer {
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(answer.as_bytes());
            } else {
                open.push(stream);
            }
        }
    });
    (port, count)
}

fn clone_from(port: u16, timeout: Duration) -> Result<GitCli, GitError> {
    let url = GitTarget::Url(format!("http://127.0.0.1:{port}/o/r.git"));
    GitCli::open(&url, None, Some(timeout))
}

#[test]
fn a_server_that_does_not_answer_is_given_up() {
    let (port, _) = serve(None);
    let started = Instant::now();
    assert!(clone_from(port, Duration::from_millis(1500)).is_err());
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn redirects_are_not_followed() {
    let (elsewhere, reached) = serve(Some("HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into()));
    let (port, asked) = serve(Some(format!(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{elsewhere}/o/r.git/info/refs\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )));
    assert!(clone_from(port, Duration::from_secs(20)).is_err());
    assert!(asked.load(Ordering::SeqCst) > 0);
    assert_eq!(reached.load(Ordering::SeqCst), 0);
}
