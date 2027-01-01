//! `avcs mcp`

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;

use avcs_hub::Submission;
use avcs_mcp::{Agent, Host, KeyError, Options, serve};
use avcs_objects::Actor;
use avcs_repo::{Signer, Writer};
use avcs_store::ObjectStore;
use serde_json::{Value as Json, json};

use crate::Output;
use crate::args::Args;
use crate::error::CliError;
use crate::hub::{connect, pull_from, push_to, url_of};
use crate::keys::{Keys, Worker};
use crate::land::{Land, Landing, explain, integrate, try_to_land};
use crate::open::open_to_write;
use crate::setup::ignore_caches;
use crate::views::ready_in;

struct Device;

/// `e` in one line, as what is wrong with a key.
fn of_key(e: CliError) -> KeyError {
    match e {
        CliError::Unread(lines) => {
            let lines: Vec<&str> = lines.iter().map(|line| line.trim()).collect();
            KeyError::Unread(lines.join(" — "))
        }
        e => KeyError::Other(e.to_string()),
    }
}

impl Host for Device {
    fn open(&self, dir: &Path) -> Result<ObjectStore, String> {
        let mut output = Output::default();
        let store = ready_in(dir, &mut output);
        // Stdout is for the protocol.
        eprint!("{}", output.err);
        store.map_err(|e| e.to_string())
    }

    fn open_to_write(&self, dir: &Path) -> Result<ObjectStore, String> {
        let mut output = Output::default();
        let store = open_to_write(dir, "nothing was written", &mut output);
        eprint!("{}", output.err);
        store.map_err(|e| e.to_string())
    }

    fn signer(&self, store: &ObjectStore, id: &str) -> Result<Option<Signer>, KeyError> {
        let keys = Keys::of(store).map_err(of_key)?;
        keys.signer(id).map_err(of_key)
    }

    fn provision(&self, store: &ObjectStore, actor: &Actor) -> Result<bool, String> {
        let mut output = Output::default();
        let made = Keys::of(store)
            .and_then(|keys| keys.provision(&actor.id, actor.kind.as_str(), &mut output));
        eprint!("{}", output.err);
        made.map_err(|e| e.to_string())
    }

    fn ignore_caches(&self, store: &ObjectStore) -> Result<(), String> {
        ignore_caches(store).map_err(|e| e.to_string())
    }

    fn exchange(
        &self,
        store: &ObjectStore,
        name: &str,
        i: &Json,
        told: &mut Vec<String>,
    ) -> Result<Json, String> {
        let mut output = Output::default();
        let answer = exchange(store, name, i, &mut output);
        eprint!("{}", output.err);
        told.extend(notes(&output.err));
        answer.map_err(|e| e.to_string())
    }

    fn pull(
        &self,
        store: &ObjectStore,
        remote: &str,
        by: &str,
        told: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut output = Output::default();
        let done = url_of(store, remote)
            .and_then(|url| connect(store, &url, Some(by), &mut output))
            .and_then(|(hub, _)| pull_from(store, &hub, &mut output));
        eprint!("{}", output.err);
        told.extend(notes(&output.err));
        done.map(|_| ()).map_err(|e| e.to_string())
    }

    fn actor(&self, store: &ObjectStore) -> Result<Option<String>, String> {
        let keys = Keys::of(store).map_err(|e| e.to_string())?;
        keys.worker(None).map_err(|e| e.to_string())
    }

    fn agent(&self, store: &ObjectStore, makes: bool) -> Result<Agent, KeyError> {
        let keys = Keys::of(store).map_err(of_key)?;
        if !makes {
            let id = keys.made().map_err(of_key)?;
            return Ok(Agent {
                id,
                ..Agent::default()
            });
        }
        let mut output = Output::default();
        let worker = keys.agent(&mut output);
        eprint!("{}", output.err);
        let (id, why_not) = match worker.map_err(of_key)? {
            Worker::Known(id) => (Some(id), None),
            Worker::Nobody => (None, None),
            Worker::Unsure(why) => (None, Some(why.join(" — "))),
        };
        Ok(Agent {
            id,
            why_not,
            notes: notes(&output.err),
        })
    }

    fn is_automatic(&self, store: &ObjectStore, id: &str) -> Result<bool, KeyError> {
        let keys = Keys::of(store).map_err(of_key)?;
        keys.is_automatic(id).map_err(of_key)
    }
}

/// What was [noted](Output::note), each note once: what is tried again says the same again.
fn notes(said: &str) -> Vec<String> {
    let mut notes: Vec<String> = Vec::new();
    for line in said.lines() {
        match (line.strip_prefix("  "), notes.last_mut()) {
            (Some(more), Some(last)) => last.push_str(&format!(" — {more}")),
            _ => notes.push(line.strip_prefix("avcs: ").unwrap_or(line).to_owned()),
        }
    }
    let mut seen = HashSet::new();
    notes.retain(|note| seen.insert(note.clone()));
    notes
}

/// The tools that need a hub.
fn exchange(
    store: &ObjectStore,
    name: &str,
    i: &Json,
    output: &mut Output,
) -> Result<Json, CliError> {
    let word = |key: &str| i[key].as_str();
    let view = word("view").unwrap_or("main");
    let at = |key: &str| url_of(store, word(key).unwrap_or("origin"));
    match name {
        "avcs.sync.pull" => {
            let (hub, _) = connect(store, &at("hub")?, None, output)?;
            // An older hub does not tell its heads.
            let there = match hub.head("main") {
                Err(e) if e.is_final() || e.is_unauthorized() => return Err(e.into()),
                there => there.unwrap_or_default(),
            };
            let mut answer = json!({});
            if i["dryRun"] == true {
                answer["pulled"] = hub.count_new(store)?.into();
                answer["dryRun"] = true.into();
            } else {
                answer["pulled"] = pull_from(store, &hub, output)?.pulled.into();
            }
            let here = store.get_ref("head:main")?;
            answer["converged"] = (here == there).into();
            answer["head"] = json!({ "local": here, "hub": there });
            Ok(answer)
        }
        "avcs.sync.push" => {
            let (hub, _) = connect(store, &at("hub")?, word("as"), output)?;
            let done = push_to(store, &hub, output)?;
            Ok(json!({ "pushed": done.pushed, "rejected": done.refused.count }))
        }
        "avcs.sync.land" => {
            let by = word("by").ok_or_else(|| CliError::told("`by` has to say who lands this"))?;
            let summary = format!("land {view}");
            let attempts = i["maxAttempts"].as_f64().unwrap_or(5.0);
            let asked = Land {
                view,
                summary: word("summary").unwrap_or(&summary),
                by,
                remote: word("hub").unwrap_or("origin"),
                workspace: word("workspace"),
                // One that is too large or too small becomes the nearest that is not.
                attempts: attempts as u32,
            };
            let (attempts, landing) = try_to_land(store, &asked, output)?;
            let (reason, detail, next) = explain(&landing);
            let mut answer = json!({ "landed": false, "reason": reason, "attempts": attempts, "nextActions": next });
            if !detail.is_empty() {
                answer["detail"] = detail.into();
            }
            match landing {
                Landing::Landed {
                    head,
                    tree_hash,
                    via,
                    ..
                } => {
                    answer = json!({
                        "landed": true, "head": head, "treeHash": tree_hash,
                        "attempts": attempts, "via": via,
                    });
                }
                Landing::Conflict { conflicts, packet } => {
                    answer["conflicts"] = conflicts;
                    if let Some(packet) = packet {
                        answer["packet"] = packet;
                    }
                }
                _ => {}
            }
            Ok(answer)
        }
        "avcs.integration.submit" => {
            let by = i["actor"]["id"].as_str();
            let by = by.ok_or_else(|| CliError::told("`actor` has to say who submits this"))?;
            let made;
            let checkpoint = match word("checkpoint") {
                Some(checkpoint) => checkpoint,
                None => {
                    let summary = format!("submit {view}");
                    let summary = word("message").unwrap_or(&summary);
                    made = Writer::new(store).checkpoint(view, summary, None)?;
                    &made
                }
            };
            let (hub, _) = connect(store, &at("remote")?, Some(by), output)?;
            let asked = Submission {
                view,
                checkpoint,
                by,
                ticket: word("ticketId"),
            };
            Ok(Json::Object(integrate(store, &hub, &asked, output)?))
        }
        "avcs.integration.status" => {
            let (hub, _) = connect(store, &at("remote")?, None, output)?;
            Ok(hub.integration(view, word("ticketId").unwrap_or_default())?)
        }
        _ => Err(CliError::told(format!("unknown tool: {name}"))),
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
