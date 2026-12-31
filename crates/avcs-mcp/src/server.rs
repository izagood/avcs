//! JSON-RPC over stdio, one message a line.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use avcs_store::find_repo_root;
use serde_json::{Value as Json, json};

use crate::answer::{Failure, envelope, string, text};
use crate::conversation::Conversations;
use crate::query::{Metrics, Repo};
use crate::resources::decoded;
use crate::watch::{Watcher, resource};
use crate::write::WRITING;
use crate::{Host, prompts, resources, surface, tools};

/// How to serve.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// `core` advertises only the tools of the canonical loop. All of them can be called anyway.
    pub profile: Option<String>,
}

/// The versions of the protocol that are spoken, the newest one first.
const VERSIONS: [&str; 5] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

const NO_METHOD: i64 = -32601;
const INTERNAL: i64 = -32603;

/// How long to wait for the client to say where it works.
const PATIENCE: Duration = Duration::from_secs(60);

/// Answer what comes in on stdin, until it ends.
pub fn serve(host: &dyn Host, options: &Options) -> io::Result<()> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let profile = options.profile.clone().or_else(|| set("AVCS_MCP_PROFILE"));
    let pinned = set("AVCS_REPO");
    let (send, lines) = sync_channel(64);
    // It ends with the process.
    thread::spawn(move || {
        for line in io::stdin().lock().split(b'\n') {
            if line.is_err() || send.send(line.unwrap_or_default()).is_err() {
                break;
            }
        }
    });
    let shown = surface::tools(profile.as_deref()).len();
    eprintln!(
        "[avcs-mcp] serving {} over stdio ({shown}/{} tools{}), avcs v{}",
        match &pinned {
            Some(repo) => format!("repo {repo} (pinned via AVCS_REPO)"),
            None => "repo per call (cwd arg → client roots → server cwd)".to_owned(),
        },
        tools::TOOLS.len(),
        if profile.as_deref() == Some("core") {
            ", profile=core"
        } else {
            ""
        },
        env!("CARGO_PKG_VERSION"),
    );
    let mut server = Server {
        host,
        profile,
        pinned,
        lines,
        waiting: VecDeque::new(),
        has_roots: false,
        is_quiet: false,
        asked: 0,
        repos: HashMap::new(),
        conversations: Conversations::new()?,
    };
    server.run(interval())
}

/// How often to look for changes; `None` for never.
fn interval() -> Option<Duration> {
    let set = std::env::var("AVCS_MCP_WATCH_MS").ok();
    let ms = match set.as_deref().map(str::trim) {
        None => 3000.0,
        Some("") => 0.0,
        Some(ms) => ms
            .parse()
            .ok()
            .filter(|ms| *ms >= 0.0 && *ms < 1e12)
            .unwrap_or(3000.0),
    };
    (ms >= 1.0).then(|| Duration::from_millis(ms as u64))
}

struct Server<'h> {
    host: &'h dyn Host,
    profile: Option<String>,
    /// The only repository to serve.
    pinned: Option<String>,
    lines: Receiver<Vec<u8>>,
    /// What came in while something else was waited for.
    waiting: VecDeque<Json>,
    /// Whether the client can say where it works.
    has_roots: bool,
    /// Whether the client wants to hear of warnings only.
    is_quiet: bool,
    /// How many requests were sent to the client.
    asked: u64,
    repos: HashMap<PathBuf, (Metrics, Watcher)>,
    conversations: Conversations,
}

/// Why a request has no result.
struct Refusal(i64, String);

impl From<Failure> for Refusal {
    fn from(why: Failure) -> Self {
        Self(INTERNAL, why)
    }
}

fn write(message: &Json) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{message}")?;
    out.flush()
}

fn notify(method: &str, params: Json) -> io::Result<()> {
    write(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
}

impl Server<'_> {
    fn run(&mut self, every: Option<Duration>) -> io::Result<()> {
        let mut next = every.map(|every| Instant::now() + every);
        loop {
            let message = match self.waiting.pop_front() {
                Some(message) => Some(message),
                None => match self.receive(next) {
                    Ok(message) => message,
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(RecvTimeoutError::Timeout) => {
                        self.look()?;
                        next = every.map(|every| Instant::now() + every);
                        continue;
                    }
                },
            };
            if let Some(message) = message {
                self.handle(&message)?;
            }
        }
    }

    /// The next message, or `None` for a line that is none.
    fn receive(&self, until: Option<Instant>) -> Result<Option<Json>, RecvTimeoutError> {
        let line = match until {
            Some(until) => {
                let left = until.saturating_duration_since(Instant::now());
                self.lines.recv_timeout(left)?
            }
            None => self
                .lines
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected)?,
        };
        Ok(serde_json::from_slice(&line).ok())
    }

    fn handle(&mut self, message: &Json) -> io::Result<()> {
        // What has no id is a notification, and what has no method an answer that nobody waits for.
        let (Some(method), Some(id)) = (message["method"].as_str(), message.get("id")) else {
            return Ok(());
        };
        let params = &message["params"];
        let answer = match self.answer(method, params) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(Refusal(code, message)) => json!({
                "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message },
            }),
        };
        write(&answer)
    }

    fn answer(&mut self, method: &str, params: &Json) -> Result<Json, Refusal> {
        match method {
            "initialize" => {
                self.has_roots = params["capabilities"]["roots"].is_object();
                self.conversations.introduce(&params["clientInfo"]);
                let asked = params["protocolVersion"].as_str();
                let version = asked
                    .filter(|v| VERSIONS.contains(v))
                    .unwrap_or(VERSIONS[0]);
                Ok(json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": {}, "resources": { "subscribe": true }, "prompts": {},
                        "logging": {},
                    },
                    "serverInfo": { "name": "avcs", "version": env!("CARGO_PKG_VERSION") },
                }))
            }
            "ping" => Ok(json!({})),
            "logging/setLevel" => {
                let level = params["level"].as_str().unwrap_or_default();
                self.is_quiet = !matches!(level, "debug" | "info");
                Ok(json!({}))
            }
            "tools/list" => Ok(json!({ "tools": surface::tools(self.profile.as_deref()) })),
            "tools/call" => self.call(params),
            "resources/list" => Ok(json!({ "resources": surface::resources() })),
            "resources/read" => {
                let dir = self.find(None)?;
                let uri = string(&params["uri"]);
                let found = self.with(&dir, false, |_, repo| resources::read(repo, &uri))?;
                Ok(json!({ "contents": [{
                    "uri": uri, "mimeType": "application/json", "text": found.to_string(),
                }] }))
            }
            "prompts/list" => Ok(json!({ "prompts": surface::prompts() })),
            "prompts/get" => {
                let dir = self.find(None)?;
                let name = string(&params["name"]);
                let args = &params["arguments"];
                let text = self.with(&dir, false, |_, repo| prompts::build(repo, &name, args))?;
                Ok(json!({ "messages": [
                    { "role": "user", "content": { "type": "text", "text": text } },
                ] }))
            }
            _ => Err(Refusal(NO_METHOD, "Method not found".to_owned())),
        }
    }

    fn call(&mut self, params: &Json) -> Result<Json, Refusal> {
        let name = string(&params["name"]);
        if !tools::TOOLS.contains(&name.as_str()) {
            return Err(Refusal::from(if surface::is_known(&name) {
                format!("`{name}` is not in the Rust version yet")
            } else {
                format!("unknown tool: {name}")
            }));
        }
        let args = &params["arguments"];
        let dir = self.find(args["cwd"].as_str())?;
        let is_verbose = args["verbose"] == true;
        let write = |answer: &Json| json!([{ "type": "text", "text": text(answer, is_verbose) }]);
        let writes = WRITING.contains(&name.as_str());
        let conversation = self.conversations.of(&params["_meta"]);
        let mut notes = Vec::new();
        let done = self.with(&dir, writes, |host, repo| {
            repo.conversation = conversation;
            let answer = tools::call(host, repo, &name, args);
            // Also what is not done can leave something behind, such as a key.
            notes = std::mem::take(&mut repo.notes);
            answer
        });
        if name == "avcs.operation.propose"
            && let (Ok(_), Some(path)) = (&done, args["path"].as_str())
            && let Some((_, watcher)) = self.repos.get_mut(&dir)
        {
            watcher.track(format!("file:{path}"));
        }
        let mut content = match &done {
            Ok(answer) => write(answer),
            Err(why) => write(&envelope(why)),
        };
        if let Some(content) = content.as_array_mut().filter(|_| !notes.is_empty()) {
            // Apart from the answer, which is the one of the reference.
            let notes = json!({ "warnings": notes });
            content.push(json!({ "type": "text", "text": text(&notes, is_verbose) }));
        }
        Ok(match done {
            Ok(_) => json!({ "content": content }),
            Err(_) => json!({ "content": content, "isError": true }),
        })
    }

    /// Ask the repository at `dir` something.
    fn with<T>(
        &mut self,
        dir: &Path,
        writes: bool,
        ask: impl FnOnce(&dyn Host, &mut Repo) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        // Others write to it as well, so it is opened each time.
        let store = match writes {
            true => self.host.open_to_write(dir)?,
            false => self.host.open(dir)?,
        };
        let (metrics, _) = self.repos.entry(dir.to_owned()).or_default();
        let notes = Vec::new();
        ask(
            self.host,
            &mut Repo {
                store,
                metrics,
                notes,
                conversation: self.conversations.of(&Json::Null),
            },
        )
    }

    /// The repository that a call is about: that of `cwd`, of where the client works, or of where
    /// this process runs. If one is set for all calls, only that.
    fn find(&mut self, cwd: Option<&str>) -> Result<PathBuf, Failure> {
        if let Some(pinned) = &self.pinned {
            return root_of(pinned).ok_or_else(|| {
                format!(
                    "AVCS_REPO={pinned} is not an AVCS repo (no .avcs/ at or above it). Run `avcs \
                     init` there, fix the path, or unset AVCS_REPO to auto-discover."
                )
            });
        }
        let mut tried: Vec<String> = Vec::new();
        let mut look = |dir: &str| {
            if dir.is_empty() {
                return None;
            }
            tried.push(dir.to_owned());
            root_of(dir)
        };
        if let Some(root) = cwd.and_then(&mut look) {
            return Ok(root);
        }
        let roots = self.roots();
        if let Some(root) = roots.iter().find_map(|dir| look(dir)) {
            return Ok(root);
        }
        let here = std::env::current_dir().unwrap_or_default();
        if let Some(root) = look(&here.to_string_lossy()) {
            return Ok(root);
        }
        let tried = if tried.is_empty() {
            "(nowhere)".to_owned()
        } else {
            tried.join(", ")
        };
        Err(format!(
            "could not locate an AVCS repo. Searched at and above: {tried}. If this is a linked \
             working tree, run `avcs worktree attach` in it to point at the main checkout's store. \
             Otherwise pass `cwd` to the tool, register the server with AVCS_REPO (`avcs mcp \
             install --repo <dir>`), or run `avcs init`."
        ))
    }

    /// The directories that the client works in, as far as it says.
    fn roots(&mut self) -> Vec<String> {
        if !self.has_roots {
            return Vec::new();
        }
        self.asked += 1;
        let id = json!(self.asked);
        if write(&json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" })).is_err() {
            return Vec::new();
        }
        let until = Instant::now() + PATIENCE;
        while let Ok(message) = self.receive(Some(until)) {
            let Some(message) = message else { continue };
            if message.get("method").is_some() || message["id"] != id {
                self.waiting.push_back(message);
                continue;
            }
            let roots = message["result"]["roots"].as_array().into_iter().flatten();
            let path = |root: &Json| {
                let uri = root["uri"].as_str()?;
                match uri.strip_prefix("file://") {
                    Some(path) => decoded(path.strip_prefix("localhost").unwrap_or(path)),
                    None => Some(uri.to_owned()),
                }
            };
            return roots.filter_map(path).collect();
        }
        Vec::new()
    }

    /// Tell the client what changed in the repositories it has asked about.
    fn look(&mut self) -> io::Result<()> {
        for (dir, (_, watcher)) in &mut self.repos {
            let Ok(store) = self.host.open(dir) else {
                continue;
            };
            // What is done here nobody asked for, so it is not counted.
            let mut uncounted = Metrics::default();
            let mut repo = Repo {
                store,
                metrics: &mut uncounted,
                notes: Vec::new(),
                conversation: self.conversations.of(&Json::Null),
            };
            for event in watcher.poll(&mut repo) {
                if let Some(uri) = resource(&event) {
                    notify("notifications/resources/updated", json!({ "uri": uri }))?;
                }
                if !self.is_quiet {
                    let params = json!({ "level": "info", "logger": "avcs", "data": event });
                    notify("notifications/message", params)?;
                }
            }
        }
        Ok(())
    }
}

fn root_of(dir: &str) -> Option<PathBuf> {
    find_repo_root(Path::new(dir))
}
