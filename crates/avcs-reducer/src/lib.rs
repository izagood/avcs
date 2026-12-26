//! The AVCS reducer: operation graph to materialized tree.
//!
//! `state = reduce(operations, evidence, decisions, policy)` is a pure function. The same
//! objects give the same tree on every replica, whatever order they are passed in. The
//! reference is the TypeScript implementation in `src/reducer`, `src/merge` and `src/policy`;
//! `test/cross/reducer.test.ts` compares the two on random histories.

mod aliases;
mod filter;
mod graph;
mod limits;
pub mod merge3;
pub mod policy;
mod reducer;
mod regions;

#[doc(hidden)]
pub use filter::{
    EDITS_EACH, Failed, Filter, Filtered, SetAside, materialize_filtered, settled_cost,
};
#[doc(hidden)]
pub use limits::Cost;
pub use limits::Limit;
pub use reducer::{
    AutoDecision, Conflict, ConflictKind, ConflictOption, OptionScore, ReduceError, ReduceInput,
    Reduction, RegionSpan, SynthBlob, conflict_id_for, contenders, keys_of, reduce, verdicts,
};
#[doc(hidden)]
pub use regions::materialize_within;
pub use regions::{FileConflict, materialize, materialize_until, synth_oid};

/// Order two strings by UTF-16 code units, as the reference implementation does.
///
/// It differs from Rust's order only between characters above U+FFFF and U+E000..U+FFFF. File
/// names may contain both, and the tree hash depends on their order.
pub fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}
