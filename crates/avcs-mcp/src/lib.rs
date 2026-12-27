//! The MCP server of AVCS: the tools, resources and prompts that agents use, over stdio.
//!
//! The reference is `src/mcp/server.ts`; `test/cross/mcp.test.ts` compares the two. Not every tool
//! of it is here yet: see [`TOOLS`].

mod answer;
mod context;
mod prompts;
mod query;
mod resources;
mod server;
mod surface;
mod tools;
mod watch;

use std::path::Path;

use avcs_store::ObjectStore;

pub use server::{Options, serve};
pub use tools::TOOLS;

/// What the server needs to know about the device it runs on.
pub trait Host {
    /// The store of the repository at `dir`, ready to be read, with the root keys that this device
    /// trusts for it.
    fn open(&self, dir: &Path) -> Result<ObjectStore, String>;

    /// Who works in this repository, if that is known.
    fn actor(&self, store: &ObjectStore) -> Result<Option<String>, String>;
}
