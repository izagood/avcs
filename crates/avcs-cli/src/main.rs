//! The `avcs` command line tool.
//!
//! Names, options, output and exit codes are those of the reference, `src/cli.ts`;
//! `test/cross/cli.test.ts` compares the two.

mod approve;
mod args;
mod bundle;
mod commands;
mod decide;
mod error;
mod git;
mod govern;
mod history;
mod hooks;
mod hub;
mod keys;
mod land;
mod mcp;
mod members;
mod open;
mod plain;
mod purge;
mod roots;
mod setup;
mod sync;
mod views;
mod watch;
mod workspace;
mod worktree;

use std::io::{self, Write};
use std::process::ExitCode;

use args::Args;
use error::CliError;
use plain::plain;

/// What a command prints, and whether it succeeded.
#[derive(Debug, Default)]
struct Output {
    out: String,
    err: String,
    failed: bool,
}

impl Output {
    /// Print a line. It stays one line of plain text, whatever a name or a description in it holds.
    fn say(&mut self, line: impl AsRef<str>) {
        self.out.push_str(&plain(line.as_ref()));
        self.out.push('\n');
    }

    /// Print `cells` on one line, with tabs between them.
    fn row(&mut self, cells: &[&str]) {
        let cells: Vec<_> = cells.iter().map(|cell| plain(cell)).collect();
        self.out.push_str(&cells.join("\t"));
        self.out.push('\n');
    }

    /// Print an empty line and then `line`.
    fn part(&mut self, line: impl AsRef<str>) {
        self.say("");
        self.say(line);
    }

    /// Print each line of `text`. Its line breaks have to be ours, not those of something stored.
    fn lines(&mut self, text: &str) {
        text.split('\n').for_each(|line| self.say(line));
    }

    /// Print a line for the person only, so that a script reading the output does not get it.
    fn note(&mut self, line: impl AsRef<str>) {
        self.complain("avcs", line.as_ref());
    }

    /// Go on with what was [noted](Self::note).
    fn note_more(&mut self, line: impl AsRef<str>) {
        self.err.push_str(&format!("  {}\n", plain(line.as_ref())));
    }

    /// Tell the person something without saying who does, as the reference does in some places.
    fn warn(&mut self, line: impl AsRef<str>) {
        self.err.push_str(&format!("{}\n", plain(line.as_ref())));
    }

    /// Print all so far, before another program prints something.
    fn flush(&mut self) {
        // Whoever reads the output may stop early, as `head` does. That is no failure.
        let _ = write(&mut io::stdout().lock(), &std::mem::take(&mut self.out));
        let _ = write(&mut io::stderr().lock(), &std::mem::take(&mut self.err));
    }

    /// Go on with what another one has.
    fn append(&mut self, other: Self) {
        self.out.push_str(&other.out);
        self.err.push_str(&other.err);
        self.failed |= other.failed;
    }

    /// Say why the command did not do what it was asked to.
    fn fail(&mut self, e: &CliError) {
        let (CliError::Lines(lines) | CliError::Signer(lines) | CliError::Unread(lines)) = e else {
            return self.complain("error", &e.to_string());
        };
        let mut lines = lines.iter();
        self.complain("error", lines.next().map_or("", String::as_str));
        lines.for_each(|line| self.err.push_str(&format!("{}\n", plain(line))));
    }

    fn complain(&mut self, who: &str, line: &str) {
        self.err.push_str(&format!("{who}: {}\n", plain(line)));
    }
}

fn main() -> ExitCode {
    let args = Args::new(std::env::args_os().skip(1));
    let mut output = Output::default();
    if let Err(e) = commands::run(&args, &mut output) {
        output.fail(&e);
        output.failed = true;
    }
    output.flush();
    if output.failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn write(to: &mut impl Write, text: &str) -> io::Result<()> {
    to.write_all(text.as_bytes())?;
    to.flush()
}
