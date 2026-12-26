//! The `avcs` command line tool.
//!
//! Names, options, output and exit codes are those of the reference, `src/cli.ts`;
//! `test/cross/cli.test.ts` compares the two.

mod args;
mod commands;
mod error;
mod open;
mod roots;
mod views;

use std::io::{self, Write};
use std::process::ExitCode;

use args::Args;

/// What a command prints, and whether it succeeded.
#[derive(Debug, Default)]
struct Output {
    out: String,
    err: String,
    failed: bool,
}

impl Output {
    /// Print a line.
    fn say(&mut self, line: impl AsRef<str>) {
        self.out.push_str(line.as_ref());
        self.out.push('\n');
    }

    /// Print a line for the person only, so that a script reading the output does not get it.
    fn note(&mut self, line: impl AsRef<str>) {
        self.err.push_str("avcs: ");
        self.err.push_str(line.as_ref());
        self.err.push('\n');
    }
}

fn main() -> ExitCode {
    let args = Args::new(std::env::args_os().skip(1));
    let mut output = Output::default();
    if let Err(e) = commands::run(&args, &mut output) {
        output.err.push_str(&format!("error: {e}\n"));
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
