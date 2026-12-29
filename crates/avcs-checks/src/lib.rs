//! What a repository is tested with: reading its `avcs-ci.yml`, and the check for repositories of
//! notes that comes with avcs.
//!
//! Nothing here runs a command or touches a disk.

mod config;
mod links;
mod notes;
mod yaml;

pub use config::{
    CONFIG_PATH, Config, ConfigError, DEFAULT_TIMEOUT, Job, MOST_BYTES, Notes, Pretest, Resources,
};
pub use notes::{Entry, NOTES, Problem, ProblemKind, check_notes};
