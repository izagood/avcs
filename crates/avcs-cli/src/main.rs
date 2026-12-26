//! The `avcs` command line tool.
//!
//! Names, options, output and exit codes are those of the reference, `src/cli.ts`;
//! `test/cross/cli.test.ts` compares the two.

mod args;
mod commands;
mod error;
mod open;
mod plain;
mod roots;
mod views;

use std::io::{self, Write};
use std::process::ExitCode;

use args::Args;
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

    fn complain(&mut self, who: &str, line: &str) {
        self.err.push_str(&format!("{who}: {}\n", plain(line)));
    }
}

fn main() -> ExitCode {
    let args = Args::new(std::env::args_os().skip(1));
    let mut output = Output::default();
    if let Err(e) = commands::run(&args, &mut output) {
        output.complain("error", &e.to_string());
        output.failed = true;
    }
    // Whoever reads the output may stop early, as `head` does. That is no failure.
    let _ = write(&mut io::stdout().lock(), &output.out);
    let _ = write(&mut io::stderr().lock(), &output.err);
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
