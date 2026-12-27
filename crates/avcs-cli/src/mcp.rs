//! `avcs mcp`

use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use avcs_mcp::{Host, Options, serve};
use avcs_store::ObjectStore;

use crate::Output;
use crate::args::Args;
use crate::error::CliError;
use crate::keys::Keys;
use crate::views::ready_at;

struct Device;

impl Host for Device {
    fn open(&self, dir: &Path) -> Result<ObjectStore, String> {
        let mut output = Output::default();
        let store = ready_at(dir, &mut output);
        // Stdout is for the protocol.
        eprint!("{}", output.err);
        store.map_err(|e| e.to_string())
    }

    fn actor(&self, store: &ObjectStore) -> Result<Option<String>, String> {
        let keys = Keys::of(store).map_err(|e| e.to_string())?;
        keys.who(None).map_err(|e| e.to_string())
    }
}

/// `avcs mcp`
pub fn mcp(args: &Args, output: &mut Output) -> Result<(), CliError> {
    match args.name(1) {
        Some("install") => install(args, output),
        Some(other) => Err(CliError::told(format!(
            "unknown mcp subcommand: {other} — use `avcs mcp` to serve or `avcs mcp install` to register"
        ))),
        None => {
            let options = Options {
                profile: args.value("--profile").map(str::to_owned),
            };
            serve(&Device, &options).map_err(CliError::at("stdio"))
        }
    }
}

/// Register this very program with the Claude Code CLI.
fn install(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let scope = args.value("-s").or(args.value("--scope")).unwrap_or("user");
    let me = std::env::current_exe().map_err(CliError::at("avcs"))?;
    let me = me.display().to_string();
    let repo = args.value("--repo").map(|dir| format!("AVCS_REPO={dir}"));
    let mut words = vec!["mcp", "add", "avcs", "-s", scope];
    if let Some(repo) = &repo {
        words.extend(["-e", repo]);
    }
    words.extend(["--", &me, "mcp"]);
    let why = match Command::new("claude").args(&words).status() {
        Ok(done) if done.success() => {
            output.part(format!(
                "registered avcs MCP server (scope: {scope}). Verify with `claude mcp list`."
            ));
            return Ok(());
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            "Claude Code CLI ('claude') not found on PATH. Register it manually:"
        }
        _ => "`claude mcp add` failed. You can register it manually:",
    };
    let quoted = |word: &&str| match word.contains(char::is_whitespace) {
        true => format!("{word:?}"),
        false => (*word).to_owned(),
    };
    let words: Vec<String> = words.iter().map(quoted).collect();
    Err(CliError::Lines(vec![
        why.to_owned(),
        format!("  claude {}", words.join(" ")),
    ]))
}
