//! The MCP server of AVCS: the tools, resources and prompts that agents use, over stdio.
//!
//! The reference is `src/mcp/server.ts`; `test/cross/mcp.test.ts` compares the two. Not every tool
//! of it is here yet: see [`TOOLS`].

mod answer;
mod context;
mod conversation;
mod prompts;
mod query;
mod resources;
mod run;
mod server;
mod surface;
mod tools;
mod trusted;
mod watch;
mod write;

use std::fmt;
use std::path::Path;

use avcs_objects::Actor;
use avcs_repo::Signer;
use avcs_store::ObjectStore;
use serde_json::Value as Json;

pub use server::{Options, serve};
pub use tools::TOOLS;

/// Who an agent writes as that names nobody with a key on this device.
#[derive(Debug, Clone, Default)]
pub struct Agent {
    /// Whose the key is that avcs made on this device by itself.
    pub id: Option<String>,
    /// If there is no such key: why, and what to do. `None` if somebody turned that off.
    pub why_not: Option<String>,
    /// What whoever asked should know.
    pub notes: Vec<String>,
}

/// Why nothing can be said of a key of this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    /// The keys are there, but this process may not read them, or reading them failed.
    Unread(String),
    /// Anything else, such as a file that is no key.
    Other(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Unread(why) | Self::Other(why)) = self;
        f.write_str(why)
    }
}

impl From<String> for KeyError {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

impl From<KeyError> for String {
    fn from(why: KeyError) -> Self {
        why.to_string()
    }
}

/// What the server needs to know about the device it runs on.
pub trait Host {
    /// The store of the repository at `dir`, ready to be read, with the root keys that this device
    /// trusts for it.
    fn open(&self, dir: &Path) -> Result<ObjectStore, String>;

    /// Like [`open`](Self::open), in the order that writing needs.
    fn open_to_write(&self, dir: &Path) -> Result<ObjectStore, String>;

    /// What to sign as `id` with, if this device has a key for them.
    fn signer(&self, store: &ObjectStore, id: &str) -> Result<Option<Signer>, KeyError>;

    /// Make a key for `actor` on this device, unless it has one, and list its public half in the
    /// store. Returns whether it was made.
    fn provision(&self, store: &ObjectStore, actor: &Actor) -> Result<bool, String>;

    /// Keep the caches of the shared paths out of git.
    fn ignore_caches(&self, store: &ObjectStore) -> Result<(), String>;

    /// Call the tool `name`, one that needs a hub, with the arguments `i`. The store was
    /// [opened to be written](Self::open_to_write). Adds to `told` what whoever asked should know
    /// besides the answer, also if there is none.
    fn exchange(
        &self,
        store: &ObjectStore,
        name: &str,
        i: &Json,
        told: &mut Vec<String>,
    ) -> Result<Json, String>;

    /// Get what the hub `remote` has and the store lacks, asking as `by`. The store was
    /// [opened to be written](Self::open_to_write). Adds to `told` what whoever asked should
    /// know, also if this fails.
    fn pull(
        &self,
        store: &ObjectStore,
        remote: &str,
        by: &str,
        told: &mut Vec<String>,
    ) -> Result<(), String>;

    /// Who works in this repository, if that is known.
    fn actor(&self, store: &ObjectStore) -> Result<Option<String>, String>;

    /// Who an agent writes as that names nobody with a key on this device. If the device has no key at
    /// all and `makes`, one is made first and listed in the store, which was
    /// [opened to be written](Self::open_to_write) then.
    fn agent(&self, store: &ObjectStore, makes: bool) -> Result<Agent, KeyError>;

    /// Whether the key that this device has for `id` is one that avcs made by itself, and `id` the
    /// name that goes with it. No person is behind such a name.
    fn is_automatic(&self, store: &ObjectStore, id: &str) -> Result<bool, KeyError>;
}
