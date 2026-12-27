//! Replays the history of a git repository as AVCS operations.
//!
//! [`import_git_history`] takes commits from any [`History`], so nothing here needs git but
//! [`GitCli`], which asks the `git` executable. The reference is `src/importer/gitHistory.ts`;
//! `test/cross/import.test.ts` compares the two.

mod git;
mod import;
mod message;

pub use git::{GitCli, GitError, GitTarget};
pub use import::{ImportError, ImportOptions, Imported, OnCommit, import_git_history};

/// What a [`History`] fails with.
pub type SourceError = Box<dyn std::error::Error + Send + Sync>;

/// Commits, each after those it was built on.
pub trait History {
    /// The next commit, or nothing after the last one.
    fn next_commit(&mut self) -> Result<Option<Commit>, SourceError>;

    /// The content of the file `path` in `commit`, which is the last one that
    /// [`next_commit`](Self::next_commit) gave and has written that file.
    fn read(&mut self, commit: &Commit, path: &str) -> Result<Vec<u8>, SourceError>;
}

/// A commit, and what it did to the one before it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Commit {
    /// Its name in git.
    pub sha: String,
    /// The first paragraph of the message, as one line.
    pub subject: String,
    /// The whole message.
    pub message: String,
    /// Who made the change.
    pub author: Person,
    /// When, as ISO 8601.
    pub author_date: String,
    /// Who else the message names as an author.
    pub co_authors: Vec<Person>,
    /// The files that are not as they were.
    pub changes: Vec<Change>,
}

/// Somebody as git knows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    /// The name, which may be empty.
    pub name: String,
    /// The address, which may be empty.
    pub email: String,
}

/// What happened to a file. One that was renamed is deleted and written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// It is new, or has another content.
    Write(String),
    /// It is gone.
    Delete(String),
}
