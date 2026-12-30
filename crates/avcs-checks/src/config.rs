//! Reading `avcs-ci.yml`.
//!
//! What is not known is refused rather than passed over: a misspelled key would otherwise leave
//! out a test without anybody seeing it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::notes::NOTES;
use crate::yaml::{self, Entry, Kind, Node, error};

/// Where the config of a repository is.
pub const CONFIG_PATH: &str = "avcs-ci.yml";
/// A config with more bytes is not read.
pub const MOST_BYTES: usize = 256 * 1024;
/// How long a job may take if it does not say so itself.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Why a config cannot be used. No value from the config is in here, only keys and names of jobs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The config has no command and does not use a check of avcs either.
    #[error("{CONFIG_PATH} has no tests")]
    NoTests,
    /// It has more than [`MOST_BYTES`].
    #[error("{CONFIG_PATH} is too large")]
    TooLarge,
    /// It is not UTF-8.
    #[error("{CONFIG_PATH} is not UTF-8")]
    NotText,
    /// Something in it is wrong.
    #[error("{CONFIG_PATH}:{line}: {what}")]
    At {
        /// The first line is 1.
        line: usize,
        /// What is wrong.
        what: String,
    },
}

type Result<T, E = ConfigError> = std::result::Result<T, E>;

/// Which jobs run on the own computer before a change is sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pretest {
    /// None.
    Off,
    /// Those that see a changed file, and those that do not say what they see.
    #[default]
    Affected,
    /// All.
    All,
}

/// The check for repositories of notes, [`check_notes`](crate::check_notes).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Notes {
    /// Files that are not looked at. A folder stands for all that is in it.
    pub skip: Vec<String>,
}

/// What a job asks of the machine, as `cpu: "2"`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resources {
    /// What it needs.
    pub requests: BTreeMap<String, String>,
    /// What it may not go beyond.
    pub limits: BTreeMap<String, String>,
}

/// Commands that run one after the other in the same place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// No other job of the config has it.
    pub name: String,
    /// The image of the container.
    pub image: Option<String>,
    /// In their order. There is at least one.
    pub commands: Vec<String>,
    /// Jobs that have to pass before.
    pub needs: Vec<String>,
    /// The name of the runners that may take it.
    pub runs_on: Option<String>,
    /// How long it may take.
    pub timeout: Duration,
    /// Whether it may reach the internet.
    pub network: bool,
    /// The files that it sees, as they are written. A job that does not say so sees all.
    pub inputs: Option<Vec<String>>,
    /// Variables for this job only.
    pub env: BTreeMap<String, String>,
    /// What it asks of the machine.
    pub resources: Resources,
}

/// What an `avcs-ci.yml` says, with the defaults filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Whether, and how, the check for notes runs.
    pub notes: Option<Notes>,
    /// In the order of the config.
    pub jobs: Vec<Job>,
    /// Variables for every job.
    pub env: BTreeMap<String, String>,
    /// Which files are tests, as they are written.
    pub tests: Option<Vec<String>>,
    /// Whether a test that fails runs once more.
    pub retry: bool,
    /// What runs before a change is sent.
    pub pretest: Pretest,
}

fn text(key: &str, node: Node) -> Result<String> {
    match node.kind {
        Kind::Text(text) if !text.contains('\0') => Ok(text),
        _ => error(node.line, format!("`{key}` has to be text")),
    }
}

fn map(key: &str, node: Node) -> Result<Vec<Entry>> {
    match node.kind {
        Kind::Map(entries) => Ok(entries),
        _ => error(node.line, format!("`{key}` has to be a map")),
    }
}

/// A list of texts, each with its line.
fn texts(key: &str, node: Node) -> Result<Vec<(usize, String)>> {
    let Kind::List(items) = node.kind else {
        return error(node.line, format!("`{key}` has to be a list"));
    };
    let one = |item: Node| Ok((item.line, text(key, item)?));
    items.into_iter().map(one).collect()
}

/// Paths from the top of the repository, at least one.
fn paths(key: &str, node: Node) -> Result<Vec<String>> {
    let at = node.line;
    let all = texts(key, node)?;
    if all.is_empty() {
        return error(at, format!("`{key}` is empty"));
    }
    let mut seen = BTreeSet::new();
    for (line, path) in &all {
        let names = path.strip_suffix('/').unwrap_or(path);
        if names.split('/').any(|n| matches!(n, "" | "." | "..")) {
            let what = format!("`{key}` has to have paths from the top of the repository");
            return error(*line, what);
        }
        if !seen.insert(names) {
            return error(*line, format!("`{key}` has a path twice"));
        }
    }
    Ok(all.into_iter().map(|(_, path)| path).collect())
}

fn is_variable(name: &str) -> bool {
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    name.chars().all(is_part) && !name.starts_with(|c: char| c.is_ascii_digit())
}

fn pairs(
    key: &str,
    node: Node,
    is_name: impl Fn(&str) -> bool,
) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for Entry {
        line,
        key: name,
        value,
    } in map(key, node)?
    {
        if name.is_empty() || !is_name(&name) {
            return error(line, format!("`{key}` has a name that cannot be used"));
        }
        let value = text(&name, value)?;
        all.insert(name, value);
    }
    Ok(all)
}

fn env(node: Node) -> Result<BTreeMap<String, String>> {
    pairs("env", node, is_variable)
}

fn timeout(node: Node) -> Result<Duration> {
    let line = node.line;
    let text = text("timeout", node)?;
    let seconds = || {
        let (number, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
        let unit = match unit {
            "s" => 1,
            "m" => 60,
            "h" => 60 * 60,
            _ => return None,
        };
        let is_number = number.bytes().all(|b| b.is_ascii_digit());
        let number: u32 = is_number.then(|| number.parse().ok())??;
        (number > 0).then(|| u64::from(number) * unit)
    };
    match seconds() {
        Some(seconds) => Ok(Duration::from_secs(seconds)),
        None => error(line, "`timeout` has to look like 90s, 45m or 2h"),
    }
}

/// `[registry[:port]/]name[:tag][@digest]`. It becomes an argument of a program, so that it must not
/// look like an option.
fn image(node: Node) -> Result<String> {
    let line = node.line;
    let image = text("image", node)?;
    let is_part = |b: u8| b.is_ascii_alphanumeric() || b"._/:@-".contains(&b);
    if image.starts_with(|c: char| c.is_ascii_alphanumeric()) && image.bytes().all(is_part) {
        return Ok(image);
    }
    error(line, "`image` has to look like registry/name:tag")
}

fn runs_on(node: Node) -> Result<String> {
    let line = node.line;
    let name = match node.kind {
        Kind::List(mut items) if items.len() == 1 => text("runs-on", items.remove(0))?,
        Kind::Text(_) => text("runs-on", node)?,
        _ => String::new(),
    };
    if name.trim().is_empty() {
        return error(line, "`runs-on` has to be the name of one kind of runner");
    }
    Ok(name)
}

fn resources(node: Node) -> Result<Resources> {
    let mut all = Resources::default();
    for Entry { line, key, value } in map("resources", node)? {
        match key.as_str() {
            "requests" => all.requests = pairs(&key, value, |_| true)?,
            "limits" => all.limits = pairs(&key, value, |_| true)?,
            _ => return error(line, format!("`{key}` is not known in `resources`")),
        }
    }
    Ok(all)
}

/// The commands of a job. None, if there is nothing in any of them.
fn commands(node: Node) -> Result<Vec<String>> {
    let all = texts("commands", node)?;
    let is_blank = |(_, command): &&(usize, String)| command.trim().is_empty();
    match all.iter().find(is_blank) {
        Some(_) if all.iter().all(|c| is_blank(&c)) => Ok(Vec::new()),
        Some((line, _)) => error(*line, "a command is empty"),
        None => Ok(all.into_iter().map(|(_, command)| command).collect()),
    }
}

fn job(name: String, node: Node) -> Result<Job> {
    let mut job = Job {
        image: None,
        commands: Vec::new(),
        needs: Vec::new(),
        runs_on: None,
        timeout: DEFAULT_TIMEOUT,
        network: false,
        inputs: None,
        env: BTreeMap::new(),
        resources: Resources::default(),
        name,
    };
    for Entry { line, key, value } in map(&job.name, node)? {
        match key.as_str() {
            "image" => job.image = Some(image(value)?),
            "commands" => job.commands = commands(value)?,
            "needs" => {
                let needs = texts("needs", value)?;
                job.needs = needs.into_iter().map(|(_, name)| name).collect();
            }
            "runs-on" => job.runs_on = Some(runs_on(value)?),
            "timeout" => job.timeout = timeout(value)?,
            "network" => {
                job.network = match text("network", value)?.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return error(line, "`network` has to be on or off"),
                }
            }
            "inputs" => job.inputs = Some(paths("inputs", value)?),
            "env" => job.env = env(value)?,
            "resources" => job.resources = resources(value)?,
            _ => return error(line, format!("`{key}` is not known in a job")),
        }
    }
    Ok(job)
}

/// `lines` has the line of each job.
fn check_needs(jobs: &[Job], lines: &[usize]) -> Result<()> {
    let at: BTreeMap<&str, usize> = jobs.iter().map(|j| j.name.as_str()).zip(0..).collect();
    let mut waits = Vec::new();
    let mut waiting: Vec<Vec<usize>> = vec![Vec::new(); jobs.len()];
    for (n, job) in jobs.iter().enumerate() {
        let mut seen = BTreeSet::new();
        for name in &job.needs {
            let Some(&needed) = at.get(name.as_str()) else {
                let what = format!("`{}` needs a job that is not there", job.name);
                return error(lines[n], what);
            };
            if !seen.insert(needed) {
                return error(lines[n], format!("`{}` needs a job twice", job.name));
            }
            waiting[needed].push(n);
        }
        waits.push(seen.len());
    }
    let mut free: Vec<usize> = (0..jobs.len()).filter(|&n| waits[n] == 0).collect();
    while let Some(done) = free.pop() {
        for &n in &waiting[done] {
            waits[n] -= 1;
            if waits[n] == 0 {
                free.push(n);
            }
        }
    }
    match waits.iter().position(|&n| n > 0) {
        Some(n) => error(lines[n], format!("`{}` can never start", jobs[n].name)),
        None => Ok(()),
    }
}

impl Config {
    /// Read the content of an `avcs-ci.yml`.
    pub fn read(content: &[u8]) -> Result<Config> {
        if content.len() > MOST_BYTES {
            return Err(ConfigError::TooLarge);
        }
        let content = std::str::from_utf8(content).map_err(|_| ConfigError::NotText)?;
        let top = yaml::read(content)?;
        if matches!(top.kind, Kind::Null) {
            return Err(ConfigError::NoTests);
        }
        let mut config = Config {
            notes: None,
            jobs: Vec::new(),
            env: BTreeMap::new(),
            tests: None,
            retry: false,
            pretest: Pretest::default(),
        };
        let mut lines = Vec::new();
        let mut skip = None;
        for Entry { line, key, value } in map(CONFIG_PATH, top)? {
            match key.as_str() {
                "uses" => {
                    if text("uses", value)? != NOTES {
                        let what = format!("`uses` can only be {NOTES} in this version of avcs");
                        return error(line, what);
                    }
                    config.notes = Some(Notes::default());
                }
                "notes" => {
                    for Entry { line, key, value } in map("notes", value)? {
                        if key != "skip" {
                            return error(line, format!("`{key}` is not known in `notes`"));
                        }
                        skip = Some((line, paths("skip", value)?));
                    }
                }
                "jobs" if matches!(value.kind, Kind::Null) => {}
                "jobs" => {
                    for Entry { line, key, value } in map("jobs", value)? {
                        if key.trim().is_empty() || key.contains(char::is_control) {
                            return error(line, "a job has a name that cannot be used");
                        }
                        config.jobs.push(job(key, value)?);
                        lines.push(line);
                    }
                }
                "env" => config.env = env(value)?,
                "tests" => config.tests = Some(paths("tests", value)?),
                "retry" => {
                    config.retry = match text("retry", value)?.as_str() {
                        "0" => false,
                        "1" => true,
                        _ => return error(line, "`retry` has to be 0 or 1"),
                    }
                }
                "pretest" => {
                    config.pretest = match text("pretest", value)?.as_str() {
                        "off" => Pretest::Off,
                        "affected" => Pretest::Affected,
                        "all" => Pretest::All,
                        _ => return error(line, "`pretest` has to be off, affected or all"),
                    }
                }
                _ => return error(line, format!("`{key}` is not known")),
            }
        }
        match (skip, &mut config.notes) {
            (Some((_, skip)), Some(notes)) => notes.skip = skip,
            (Some((line, _)), None) => {
                return error(line, format!("`notes` is only for `uses: {NOTES}`"));
            }
            (None, _) => {}
        }
        let empty = config.jobs.iter().position(|j| j.commands.is_empty());
        if config.notes.is_none() && config.jobs.iter().all(|j| j.commands.is_empty()) {
            return Err(ConfigError::NoTests);
        }
        if let Some(n) = empty {
            return error(
                lines[n],
                format!("`{}` has no commands", config.jobs[n].name),
            );
        }
        check_needs(&config.jobs, &lines)?;
        Ok(config)
    }
}
