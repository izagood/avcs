use std::ffi::OsString;

use crate::error::CliError;

/// Every option that takes the word after it, in all commands of the reference and of this tool.
const VALUED: [&str; 43] = [
    "--approvals",
    "--as",
    "--at",
    "--author",
    "--bound-evidence",
    "--cache",
    "--carry-approvals",
    "--checks",
    "--choose",
    "--evidence-mode",
    "--finalize-role",
    "--force-push",
    "--freshness-ms",
    "--intent",
    "--key",
    "--key-from",
    "--kind",
    "--line",
    "--max-attempts",
    "--message",
    "--mode",
    "--out",
    "--owner-approval",
    "--policy",
    "--port",
    "--profile",
    "--public-key",
    "--reason",
    "--remote",
    "--replaces",
    "--repo",
    "--reserve-ttl-ms",
    "--role",
    "--root-key",
    "--scope",
    "--seen",
    "--signed-ops",
    "--to",
    "--up-to-date",
    "--view",
    "--workspace",
    "-m",
    "-s",
];

/// The words after the program's name.
#[derive(Debug)]
pub struct Args(Vec<String>);

impl Args {
    /// Takes the words as they are. What is not Unicode cannot name anything in a store.
    pub fn new(words: impl IntoIterator<Item = OsString>) -> Self {
        let text = |w: OsString| w.to_string_lossy().into_owned();
        Self(words.into_iter().map(text).collect())
    }

    /// The command. Asking for help anywhere makes it `help`, except as the value of an option.
    pub fn command(&self) -> Option<&str> {
        let first = self.0.first()?.as_str();
        match first {
            "--version" | "-v" if !self.asks_for_help() => Some("version"),
            "--help" | "-h" => Some("help"),
            _ if self.asks_for_help() => Some("help"),
            _ => Some(first),
        }
    }

    fn asks_for_help(&self) -> bool {
        let mut words = self.0.iter().skip(1);
        while let Some(word) = words.next() {
            if VALUED.contains(&word.as_str()) {
                words.next();
            } else if word == "--help" || word == "-h" {
                return true;
            }
        }
        false
    }

    /// The word at `i`, where the command is 0, whatever it looks like.
    pub fn word(&self, i: usize) -> Option<&str> {
        self.0.get(i).map(String::as_str)
    }

    /// The word at `i`, unless it is an option.
    pub fn name(&self, i: usize) -> Option<&str> {
        self.word(i)
            .filter(|w| !w.is_empty() && !w.starts_with("--"))
    }

    /// The words from `i` on that are neither options nor their values.
    pub fn names(&self, i: usize) -> Vec<&str> {
        let mut names = Vec::new();
        let mut words = self.0.iter().map(String::as_str).skip(i);
        while let Some(word) = words.next() {
            if VALUED.contains(&word) {
                words.next();
            } else if !word.is_empty() && !word.starts_with('-') {
                names.push(word);
            }
        }
        names
    }

    /// The word after `option`.
    pub fn value(&self, option: &str) -> Option<&str> {
        let at = self.0.iter().position(|w| w == option)?;
        self.word(at + 1).filter(|w| !w.is_empty())
    }

    /// The word after `option`. Fails if the option is there without one.
    pub fn needed_value(&self, option: &str) -> Result<Option<&str>, CliError> {
        match self.value(option) {
            None if self.has(option) => Err(CliError::told(format!(
                "{option} needs a value (e.g. `{option} <checkpoint>`)"
            ))),
            value => Ok(value),
        }
    }

    /// Whether `option` was given.
    pub fn has(&self, option: &str) -> bool {
        self.0.iter().any(|w| w == option)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(words: &[&str]) -> Option<String> {
        let args = Args::new(words.iter().map(OsString::from));
        args.command().map(str::to_owned)
    }

    #[test]
    fn asking_for_help_never_runs_the_command() {
        assert_eq!(command(&["pack", "--help"]).as_deref(), Some("help"));
        assert_eq!(command(&["root", "rm", "-h"]).as_deref(), Some("help"));
        assert_eq!(command(&["-v", "--help"]).as_deref(), Some("help"));
        assert_eq!(command(&["commit", "-m", "-h"]).as_deref(), Some("commit"));
        assert_eq!(command(&["-v"]).as_deref(), Some("version"));
        assert_eq!(command(&[]), None);
    }
}
