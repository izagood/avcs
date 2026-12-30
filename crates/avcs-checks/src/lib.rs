//! What a repository is tested with: reading its `avcs-ci.yml`, and the check for repositories of
//! notes that comes with avcs.
//!
//! Nothing here runs a command or touches a disk.

mod config;
mod links;
mod notes;
mod shown;
mod yaml;

pub use config::{
    CONFIG_PATH, Command, Config, ConfigError, DEFAULT_TIMEOUT, Job, MOST_BYTES, Notes, Pretest,
    Reading, Resources, Unused,
};
pub use notes::{
    Entry, MOST_NOTE_BYTES, MOST_PROBLEMS, NOTES, Problem, ProblemKind, Problems, check_notes,
};
