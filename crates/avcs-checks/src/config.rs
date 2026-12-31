//! Reading `avcs-ci.yml`.
//!
//! What is not known is refused rather than passed over: a misspelled key would otherwise leave
//! out a test without anybody seeing it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::links::is_folder;
use crate::notes::{self, NOTES};
use crate::shown::{is_control, shown};
use crate::yaml::{self, Entry, Kind, Node, error};

/// Where the config of a repository is.
pub const CONFIG_PATH: &str = "avcs-ci.yml";
/// A config with more bytes is not read.
pub const MOST_BYTES: usize = 256 * 1024;
/// How long a job may take if it does not say so itself.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

// A config that was read once has to be read ever after, so that none of these may become less.
const MOST_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const MOST_JOBS: usize = 100;
/// In all jobs together.
const MOST_COMMANDS: usize = 1000;
/// In all jobs together.
const MOST_NEEDS: usize = 1000;
/// In one list.
const MOST_PATHS: usize = 1000;
/// In `requests`, and in `limits`.
const MOST_RESOURCES: usize = 20;
/// In the name of a job, a command, a runner or a resource, and in what is asked of a resource.
const MOST_NAME_BYTES: usize = 100;

/// Jobs that begin like this are those of avcs.
const OWN_JOBS: &str = "avcs:";
/// Variables that begin like this are those of the runner.
const OWN_VARIABLES: &str = "AVCS_CI_";
/// What an old config can run on. The first two come with every change.
const TRIGGERS: [&str; 4] = ["object.push", "proposal", "manual", "schedule"];

/// Why a config cannot be used. No value from the config is in here, only keys and names of jobs.
/// They are cut where they are long, and what would act on a terminal is written as `\u202e`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The config has no command and does not use a check of avcs either.
    #[error("{CONFIG_PATH} has no tests")]
    NoTests,
    /// It is a symbolic link or a folder.
    #[error("{CONFIG_PATH} has to be a file")]
    NotFile,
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

/// One command of a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    /// What it is called in the results.
    pub name: Option<String>,
    /// What a shell gets.
    pub run: String,
}

/// Commands that run one after the other in the same place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// No other job of the config has it.
    pub name: String,
    /// The image of the container.
    pub image: Option<String>,
    /// In their order. There is at least one.
    pub commands: Vec<Command>,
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

/// A key of an older avcshub that is still allowed, but says nothing here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unused {
    /// The first line is 1.
    pub line: usize,
    /// `on`, `schedule` or `check`.
    pub key: &'static str,
}

/// A config, and what there is to tell about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// What it says. Nothing in here depends on what is unused.
    pub config: Config,
    /// In the order of the lines.
    pub unused: Vec<Unused>,
}

fn text(key: &str, node: Node) -> Result<String> {
    match node.kind {
        Kind::Text(text) if !text.contains('\0') => Ok(text),
        _ => error(node.line, format!("`{}` has to be text", shown(key))),
    }
}

fn map(key: &str, node: Node) -> Result<Vec<Entry>> {
    match node.kind {
        Kind::Map(entries) => Ok(entries),
        _ => error(node.line, format!("`{}` has to be a map", shown(key))),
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

/// The name of a `what`.
fn check_name(what: &str, line: usize, name: &str) -> Result<()> {
    if name.trim().is_empty() || name.contains(is_control) {
        return error(line, format!("a {what} has a name that cannot be used"));
    }
    if name.len() > MOST_NAME_BYTES {
        let what = format!("the name of a {what} has more than {MOST_NAME_BYTES} bytes");
        return error(line, what);
    }
    Ok(())
}

/// Paths from the top of the repository, at least one. Only in `tests` a `*` stands for others, and
/// only one step: `?`, `[` and `**` are not in them.
fn paths(key: &str, node: Node) -> Result<Vec<String>> {
    let at = node.line;
    let all = texts(key, node)?;
    if all.is_empty() {
        return error(at, format!("`{key}` is empty"));
    }
    if all.len() > MOST_PATHS {
        return error(at, format!("`{key}` has more than {MOST_PATHS} paths"));
    }
    let mut seen = BTreeSet::new();
    for (line, path) in &all {
        let names = path.strip_suffix('/').unwrap_or(path);
        if names.split('/').any(|n| matches!(n, "" | "." | "..")) {
            let what = format!("`{key}` has to have paths from the top of the repository");
            return error(*line, what);
        }
        let what = if key == "tests" {
            (path.contains(['?', '[']) || path.contains("**"))
                .then(|| "`tests` has to have paths without `?`, `[` and `**`".to_owned())
        } else {
            path.contains(['*', '?', '['])
                .then(|| format!("`{key}` has to name files and folders, without `*`, `?` and `[`"))
        };
        if let Some(what) = what {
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

fn env(node: Node) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for Entry { line, key, value } in map("env", node)? {
        if key.is_empty() || !is_variable(&key) {
            return error(line, "`env` has a name that cannot be used");
        }
        if key.starts_with(OWN_VARIABLES) {
            let what = format!("names with {OWN_VARIABLES} are for the runner");
            return error(line, what);
        }
        let value = text(&key, value)?;
        all.insert(key, value);
    }
    Ok(all)
}

/// `requests` or `limits`. They become arguments of a program, so that none may look like an option.
fn amounts(key: &str, node: Node) -> Result<BTreeMap<String, String>> {
    let at = node.line;
    let is_short = |text: &str| (1..=MOST_NAME_BYTES).contains(&text.len());
    let is_name = |name: &str| {
        let is_part = |b: u8| b.is_ascii_alphanumeric() || b"._/-".contains(&b);
        name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.bytes().all(is_part)
    };
    let is_amount = |text: &str| {
        let is_part = |b: u8| b.is_ascii_alphanumeric() || b == b'.';
        text.starts_with(|c: char| c.is_ascii_digit()) && text.bytes().all(is_part)
    };
    let mut all = BTreeMap::new();
    for Entry {
        line,
        key: name,
        value,
    } in map(key, node)?
    {
        if !is_short(&name) || !is_name(&name) {
            return error(line, format!("`{key}` has a name that cannot be used"));
        }
        let at = value.line;
        let value = text(&name, value)?;
        if !is_short(&value) || !is_amount(&value) {
            return error(at, format!("`{name}` has to look like 2, 0.5 or 512Mi"));
        }
        all.insert(name, value);
    }
    if all.len() > MOST_RESOURCES {
        return error(at, format!("`{key}` has more than {MOST_RESOURCES} names"));
    }
    Ok(all)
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
    match seconds().map(Duration::from_secs) {
        Some(time) if time > MOST_TIMEOUT => error(line, "`timeout` can be 24h at most"),
        Some(time) => Ok(time),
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
        _ => return error(line, "`runs-on` has to be the name of one kind of runner"),
    };
    check_name("runner", line, &name)?;
    Ok(name)
}

fn resources(node: Node) -> Result<Resources> {
    let mut all = Resources::default();
    for Entry { line, key, value } in map("resources", node)? {
        match key.as_str() {
            "requests" => all.requests = amounts(&key, value)?,
            "limits" => all.limits = amounts(&key, value)?,
            _ => {
                let what = format!("`{}` is not known in `resources`", shown(&key));
                return error(line, what);
            }
        }
    }
    Ok(all)
}

/// A text, or `{name, run}`.
fn command(node: Node) -> Result<(usize, Command)> {
    let at = node.line;
    if !matches!(node.kind, Kind::Map(_)) {
        let run = text("commands", node)?;
        return Ok((at, Command { name: None, run }));
    }
    let (mut name, mut run) = (None, None);
    for Entry { line, key, value } in map("commands", node)? {
        match key.as_str() {
            "name" => {
                let said = text("name", value)?;
                check_name("command", line, &said)?;
                name = Some(said);
            }
            "run" => run = Some(text("run", value)?),
            _ => {
                let what = format!("`{}` is not known in a command", shown(&key));
                return error(line, what);
            }
        }
    }
    match (name, run) {
        (Some(name), Some(run)) => {
            let name = Some(name);
            Ok((at, Command { name, run }))
        }
        _ => error(
            at,
            "a command has to be a text, or to have `name` and `run`",
        ),
    }
}

/// The commands of a job. None, if there is nothing in any of them.
fn commands(node: Node) -> Result<Vec<Command>> {
    let Kind::List(items) = node.kind else {
        return error(node.line, "`commands` has to be a list");
    };
    let all: Vec<_> = items.into_iter().map(command).collect::<Result<_>>()?;
    let is_blank = |(_, command): &&(usize, Command)| command.run.trim().is_empty();
    match all.iter().find(is_blank) {
        Some(_) if all.iter().all(|c| is_blank(&c)) => Ok(Vec::new()),
        Some((line, _)) => error(*line, "a command is empty"),
        None => Ok(all.into_iter().map(|(_, command)| command).collect()),
    }
}

/// What an old config ran on. One that did not run with every change may well deploy something, and
/// must not become a test.
fn check_triggers(node: Node) -> Result<()> {
    let at = node.line;
    let all = texts("on", node)?;
    if let Some((line, _)) = all.iter().find(|(_, t)| !TRIGGERS.contains(&t.as_str())) {
        let what = format!("`on` can only have {}", TRIGGERS.join(", "));
        return error(*line, what);
    }
    if !all.iter().any(|(_, t)| TRIGGERS[..2].contains(&t.as_str())) {
        let what =
            "this config did not run with every change: `on` has neither object.push nor proposal";
        return error(at, what);
    }
    Ok(())
}

fn job(name: String, node: Node, unused: &mut Vec<Unused>) -> Result<Job> {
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
            "check" => {
                text("check", value)?;
                unused.push(Unused { line, key: "check" });
            }
            "artifacts" => {
                return error(line, "`artifacts` is not supported: a test keeps no files");
            }
            "environment" => {
                return error(
                    line,
                    "`environment` is not supported: a test does not deploy",
                );
            }
            "k8s" => {
                let what = "`k8s` is not supported: the runner decides where a job runs";
                return error(line, what);
            }
            _ => return error(line, format!("`{}` is not known in a job", shown(&key))),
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
                let what = format!("`{}` needs a job that is not there", shown(&job.name));
                return error(lines[n], what);
            };
            if !seen.insert(needed) {
                return error(
                    lines[n],
                    format!("`{}` needs a job twice", shown(&job.name)),
                );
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
        Some(n) => error(
            lines[n],
            format!("`{}` can never start", shown(&jobs[n].name)),
        ),
        None => Ok(()),
    }
}

impl Config {
    /// Whether there is a config among `files`, which are all files of a folder by their paths. It
    /// has to be a file, so that this comes before its content is read.
    pub fn is_in(files: &BTreeMap<String, notes::Entry>) -> Result<bool> {
        match files.get(CONFIG_PATH) {
            Some(notes::Entry::File) => Ok(true),
            Some(notes::Entry::Link(_)) => Err(ConfigError::NotFile),
            None if is_folder(files, CONFIG_PATH) => Err(ConfigError::NotFile),
            None => Ok(false),
        }
    }

    /// Read the content of an `avcs-ci.yml`.
    pub fn read(content: &[u8]) -> Result<Reading> {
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
        let mut unused = Vec::new();
        let (mut commands, mut needs) = (0, 0);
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
                            let what = format!("`{}` is not known in `notes`", shown(&key));
                            return error(line, what);
                        }
                        skip = Some((line, paths("skip", value)?));
                    }
                }
                "jobs" if matches!(value.kind, Kind::Null) => {}
                "jobs" => {
                    for Entry { line, key, value } in map("jobs", value)? {
                        check_name("job", line, &key)?;
                        if key.starts_with(OWN_JOBS) {
                            let what = format!("names with {OWN_JOBS} are for the jobs of avcs");
                            return error(line, what);
                        }
                        let job = job(key, value, &mut unused)?;
                        commands += job.commands.len();
                        needs += job.needs.len();
                        config.jobs.push(job);
                        lines.push(line);
                        let too_many = [
                            (config.jobs.len(), MOST_JOBS, "jobs"),
                            (commands, MOST_COMMANDS, "commands in all jobs"),
                            (needs, MOST_NEEDS, "names in the `needs` of all jobs"),
                        ];
                        if let Some((_, most, what)) = too_many.iter().find(|(n, most, _)| n > most)
                        {
                            return error(line, format!("there are more than {most} {what}"));
                        }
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
                "on" => {
                    check_triggers(value)?;
                    unused.push(Unused { line, key: "on" });
                }
                "schedule" => {
                    text("schedule", value)?;
                    unused.push(Unused {
                        line,
                        key: "schedule",
                    });
                }
                "zones" => return error(line, "`zones` is not supported yet"),
                _ => return error(line, format!("`{}` is not known", shown(&key))),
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
                format!("`{}` has no commands", shown(&config.jobs[n].name)),
            );
        }
        check_needs(&config.jobs, &lines)?;
        Ok(Reading { config, unused })
    }
}
