//! The AVCS on-disk object store, format-compatible with `src/store` (TypeScript).
//!
//! Both implementations may open the same `.avcs` directory, also at the same time: they
//! share the object encoding, the append-only logs, the lock protocol and the packfiles.
//!
//! ```text
//! objects/<aa>/<oid>.json   immutable objects, canonical CBOR (older ones: JSON)
//! packs/pack-<n>.{pack,idx} non-blob objects folded together
//! oplog, objlog             oids in arrival order
//! refs/<name>, HEAD         mutable pointers
//! indexes/entity/           entity key -> operation oids
//! locks/                    cross-process locks
//! ```

mod batch;
mod compare;
mod condition;
mod error;
mod fsck;
mod fsio;
pub mod keystore;
mod leftovers;
pub mod lock;
mod logs;
pub mod membership;
mod oid;
mod pack;
pub mod redaction;
mod refs;
mod store;
mod unread;

pub use batch::Batch;
pub use compare::{Comparison, Listed};
pub use error::StoreError;
pub use fsck::{Corrupt, FsckReport};
pub use leftovers::Leftovers;
pub use logs::{OpLogEntry, OpMeta};
pub use store::{ObjectStore, Put, find_repo_root, is_repo, resolve_store_dir};
