//! Running the checks of a validation.

use std::collections::hash_map::RandomState;
use std::fs::DirBuilder;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use crate::answer::{Failure, told};

/// How long a command may take.
const TIME: Duration = Duration::from_secs(30);
/// How much of each output is read. A command that writes more is stopped.
const OUTPUT: usize = 16_000;
/// How much of what happened is kept.
const DETAIL: usize = 2000;

/// A new directory for the files of a view.
pub fn fresh_dir() -> Result<PathBuf, Failure> {
    let parent = std::env::temp_dir();
    let mut to = DirBuilder::new();
    // The files are for nobody else to read.
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut to, 0o700);
    let mut tries = 0;
    loop {
        // Seeded anew each time.
        let name = RandomState::new().build_hasher().finish();
        let dir = parent.join(format!("avcs-validate-{name:016x}"));
        match to.create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 16 => tries += 1,
            made => return made.map(|()| dir).map_err(told),
        }
    }
}

/// How a command ended: with which code, if it did by itself, or why it did not.
struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
    why: Option<String>,
}

/// Run `command` in `dir`. Returns whether it succeeded, and what happened in words.
pub fn check(command: &str, dir: &Path) -> (bool, String) {
    let ran = run(command, dir).unwrap_or_else(|e| Ran {
        code: None,
        out: String::new(),
        err: String::new(),
        why: Some(e.to_string()),
    });
    let code = ran.code.map_or("null".to_owned(), |code| code.to_string());
    let mut parts = vec![format!("$ {command}"), format!("exit: {code}")];
    parts.extend(ran.why.map(|why| format!("spawn-error: {why}")));
    for (name, text) in [("stdout", &ran.out), ("stderr", &ran.err)] {
        if !text.trim().is_empty() {
            parts.push(format!("--- {name} ---\n{text}"));
        }
    }
    let all: Vec<u16> = parts.join("\n").encode_utf16().collect();
    let mut detail = String::from_utf16_lossy(&all[..all.len().min(DETAIL)]);
    if all.len() > DETAIL {
        let more = all.len() - DETAIL;
        detail.push_str(&format!("\n…[truncated {more} chars]"));
    }
    (ran.code == Some(0), detail)
}

fn run(command: &str, dir: &Path) -> io::Result<Ran> {
    let mut child = Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(dir)
        // The one of this process is for the protocol.
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let (send, pieces) = channel();
    let outputs: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|o| Box::new(o) as _),
        child.stderr.take().map(|o| Box::new(o) as _),
    ];
    for (which, output) in outputs.into_iter().enumerate() {
        let (send, Some(mut output)) = (send.clone(), output) else {
            continue;
        };
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count @ 1..) = output.read(&mut buffer) {
                if send.send((which, buffer[..count].to_vec())).is_err() {
                    break;
                }
            }
        });
    }
    drop(send);
    let until = Instant::now() + TIME;
    let mut read = [Vec::new(), Vec::new()];
    let mut why = None;
    loop {
        match pieces.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok((which, piece)) => {
                read[which].extend(piece);
                if String::from_utf8_lossy(&read[which]).encode_utf16().count() > OUTPUT {
                    let name = ["stdout", "stderr"][which];
                    why = Some(format!("{name} maxBuffer length exceeded"));
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                why = Some(format!("Command failed: {command}"));
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    // One that closed its outputs may still be running.
    while why.is_none() && child.try_wait()?.is_none() {
        if Instant::now() >= until {
            why = Some(format!("Command failed: {command}"));
        }
        thread::sleep(Duration::from_millis(5));
    }
    if why.is_some() {
        // It may have ended just now.
        let _ = child.kill();
    }
    let status = child.wait()?;
    let code = status.code().filter(|_| why.is_none());
    if code.is_none() && why.is_none() {
        why = Some(format!("Command failed: {command}"));
    }
    let [out, err] = read.map(|bytes| {
        let units: Vec<u16> = String::from_utf8_lossy(&bytes).encode_utf16().collect();
        String::from_utf16_lossy(&units[..units.len().min(OUTPUT)])
    });
    Ok(Ran {
        code,
        out,
        err,
        why,
    })
}
