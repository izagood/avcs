//! Reading `avcs-ci.yml`.

use std::collections::BTreeMap;
use std::time::Duration;

use avcs_checks::{Config, ConfigError, DEFAULT_TIMEOUT, MOST_BYTES, Notes, Pretest, Resources};

fn read(text: &str) -> Config {
    Config::read(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"))
}

/// The line that is wrong, and what.
fn wrong(text: &str) -> (usize, String) {
    match Config::read(text.as_bytes()) {
        Err(ConfigError::At { line, what }) => (line, what),
        other => panic!("{other:?}\n{text}"),
    }
}

fn job_with(line: &str) -> String {
    format!("jobs:\n  a:\n    commands: [x]\n    {line}\n")
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    let own = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
    pairs.iter().map(own).collect()
}

#[test]
fn a_config_with_everything() {
    let config = read(
        r#"
# Tests of the shop.
uses: avcs:notes/1
notes: {skip: [docs/merging.md, old/]}
tests: [test/, src/check.rs]
retry: 1
pretest: all
env: {CI: true, LEVEL: 010}
jobs:
  build:
    image: ghcr.io/acme/build:1.2@sha256:00ff
    runs-on: linux
    commands:
      - cargo build --locked
      - |
        cargo test
        cargo doc
  login:
    needs: [build]
    runs-on: [large]
    timeout: 45m
    network: on
    inputs: [src/login/, Cargo.lock]
    env: {EMPTY: "", PORT: 8080}
    resources: {requests: {cpu: 2}, limits: {memory: 4Gi}}
    commands: ["true"]
"#,
    );
    let skip = vec!["docs/merging.md".to_owned(), "old/".to_owned()];
    assert_eq!(config.notes, Some(Notes { skip }));
    assert_eq!(config.tests.unwrap(), ["test/", "src/check.rs"]);
    assert!(config.retry);
    assert_eq!(config.pretest, Pretest::All);
    assert_eq!(config.env, map(&[("CI", "true"), ("LEVEL", "010")]));
    let [build, login] = &config.jobs[..] else {
        panic!("{:?}", config.jobs);
    };
    assert_eq!(build.name, "build");
    assert_eq!(
        build.image.as_deref(),
        Some("ghcr.io/acme/build:1.2@sha256:00ff")
    );
    assert_eq!(build.runs_on.as_deref(), Some("linux"));
    assert_eq!(
        build.commands,
        ["cargo build --locked", "cargo test\ncargo doc\n"]
    );
    assert_eq!(login.needs, ["build"]);
    assert_eq!(login.runs_on.as_deref(), Some("large"));
    assert_eq!(login.timeout, Duration::from_secs(45 * 60));
    assert!(login.network);
    assert_eq!(
        login.inputs.as_deref().unwrap(),
        ["src/login/", "Cargo.lock"]
    );
    assert_eq!(login.env, map(&[("EMPTY", ""), ("PORT", "8080")]));
    let resources = Resources {
        requests: map(&[("cpu", "2")]),
        limits: map(&[("memory", "4Gi")]),
    };
    assert_eq!(login.resources, resources);
}

#[test]
fn what_is_not_said_has_a_default() {
    let config = read("jobs: {a: {commands: [x]}}");
    let job = &config.jobs[0];
    assert_eq!(job.timeout, DEFAULT_TIMEOUT);
    assert_eq!(DEFAULT_TIMEOUT, Duration::from_secs(1800));
    assert!(!job.network && !config.retry);
    assert_eq!(config.pretest, Pretest::Affected);
    assert_eq!(
        (&job.inputs, &job.image, &job.runs_on),
        (&None, &None, &None)
    );
    assert_eq!((&config.notes, &config.tests), (&None, &None));
    let said = "retry: 0\npretest: affected\njobs: {a: {commands: [x], timeout: 30m, network: off, needs: []}}";
    assert_eq!(read(said), config);
}

#[test]
fn one_line_is_enough_for_notes() {
    for text in ["uses: avcs:notes/1", "\u{feff}uses: 'avcs:notes/1'\r\n"] {
        let config = read(text);
        assert_eq!(config.notes, Some(Notes::default()));
        assert!(config.jobs.is_empty());
    }
    let (line, what) = wrong("\nuses: avcs:notes/2");
    assert_eq!(line, 2);
    assert!(what.contains("this version of avcs"), "{what}");
    wrong("uses: [avcs:notes/1]");
    wrong("uses: avcs:notes/1\nnotes: {skip: []}");
    wrong("uses: avcs:notes/1\nnotes: {only: [a.md]}");
    // Without the check itself nothing would be skipped.
    let (line, _) = wrong("jobs: {a: {commands: [x]}}\nnotes: {skip: [a.md]}");
    assert_eq!(line, 2);
}

#[test]
fn a_config_without_a_command_has_no_tests() {
    for text in [
        "",
        "# nothing yet\n",
        "---\n",
        "~",
        "retry: 1",
        "jobs:",
        "jobs: {}",
        "jobs: {a: {image: node}}",
        "jobs: {a: {commands: []}, b: {commands: ['', ' ']}}",
    ] {
        assert_eq!(
            Config::read(text.as_bytes()),
            Err(ConfigError::NoTests),
            "{text}"
        );
    }
}

#[test]
fn a_job_without_commands_does_not_pass_among_others() {
    let (line, what) = wrong("jobs:\n  a: {commands: [x]}\n  b: {image: node}");
    assert_eq!(line, 3);
    assert!(what.contains("`b` has no commands"), "{what}");
    wrong("uses: avcs:notes/1\njobs: {b: {commands: []}}");
    assert_eq!(
        wrong("jobs:\n  a:\n    commands:\n      - x\n      - ''").0,
        5
    );
}

#[test]
fn what_is_not_known_is_refused() {
    assert_eq!(
        wrong("jobs: {a: {commands: [x]}}\nretries: 1"),
        (2, "`retries` is not known".into())
    );
    for line in [
        "input: [src]",
        "environment: production",
        "k8s: {nodeSelector: {disk: ssd}}",
        "resources: {request: {cpu: 1}}",
    ] {
        assert_eq!(wrong(&job_with(line)).0, 4, "{line}");
    }
}

#[test]
fn values_that_cannot_be_meant() {
    for line in [
        "timeout: 30",
        "timeout: 0m",
        "timeout: -5m",
        "timeout: 5d",
        "timeout: 99999999999h",
        "timeout: 5분",
        "network: yes",
        "network: true",
        "image: --privileged",
        "image: a b",
        "image: ''",
        "image:",
        "runs-on: []",
        "runs-on: [linux, large]",
        "runs-on: ''",
        "inputs: []",
        "inputs: src",
        "inputs: [/etc/passwd]",
        "inputs: [../other]",
        "inputs: [a//b]",
        "inputs: [./a]",
        "inputs: [a, a/]",
        "env: {1A: x}",
        "env: {A-B: x}",
        "env: {A: [x]}",
        "env: {A: }",
        "env: {A: \"\\0\"}",
        "needs: a",
        "resources: {limits: [1]}",
    ] {
        assert_eq!(wrong(&job_with(line)).0, 4, "{line}");
    }
    for line in [
        "retry: 2",
        "retry: true",
        "pretest: on",
        "tests: []",
        "env: [A]",
    ] {
        assert_eq!(
            wrong(&format!("jobs: {{a: {{commands: [x]}}}}\n{line}")).0,
            2,
            "{line}"
        );
    }
    wrong("- a");
    wrong("text");
    wrong("jobs: [a]");
    wrong("jobs: {a: x}");
    wrong("jobs: {'': {commands: [x]}}");
    wrong("jobs: {a: {commands: x}}");
    wrong("jobs: {a: {commands: [{run: x}]}}");
}

#[test]
fn a_value_is_not_in_the_error() {
    for line in [
        "env: {A-B: hunter2}",
        "image: hunter2 x",
        "network: hunter2",
        "env: hunter2",
    ] {
        let (_, what) = wrong(&job_with(line));
        assert!(!what.contains("hunter2"), "{what}");
    }
}

#[test]
fn jobs_that_need_each_other() {
    let jobs = |needs: &[(&str, &str)]| {
        let one = |(name, needs): &(&str, &str)| {
            format!("  {name}: {{commands: [x], needs: [{needs}]}}\n")
        };
        format!("jobs:\n{}", needs.iter().map(one).collect::<String>())
    };
    let config = read(&jobs(&[("d", "c, b"), ("b", "a"), ("c", "a"), ("a", "")]));
    assert_eq!(config.jobs[0].needs, ["c", "b"]);
    assert_eq!(wrong(&jobs(&[("a", ""), ("b", "x")])).0, 3);
    assert_eq!(wrong(&jobs(&[("a", ""), ("b", "a, a")])).0, 3);
    assert_eq!(wrong(&jobs(&[("a", ""), ("b", "b")])).0, 3);
    let (line, what) = wrong(&jobs(&[("a", ""), ("b", "a, d"), ("c", "b"), ("d", "c")]));
    assert_eq!((line, what.as_str()), (3, "`b` can never start"));
}

#[test]
fn only_plain_yaml_is_read() {
    assert_eq!(wrong("jobs: {a: {commands: [x]}}\njobs: {}").0, 2);
    assert_eq!(
        wrong("jobs:\n  a: {commands: [x]}\n  \"a\": {commands: [y]}").0,
        3
    );
    wrong("jobs: &all {a: {commands: [x]}}");
    wrong("jobs: {a: {commands: [&c x, *c]}}");
    wrong("jobs: {a: {commands: [!!str x]}}");
    wrong("jobs: {a: {commands: [x]}}\n---\nretry: 1");
    wrong("jobs: {a: {commands: [x}");
    wrong("? [a]\n: b");
    wrong(&format!("jobs: {}", "[".repeat(10_000)));
    let nested = |n| format!("jobs: {}{}", "[".repeat(n), "]".repeat(n));
    assert!(wrong(&nested(15)).1.contains("has to be a map"));
    assert!(wrong(&nested(20)).1.contains("in each other"));
    let deep: String = (0..200).map(|n| format!("{}a:\n", " ".repeat(n))).collect();
    wrong(&deep);
}

#[test]
fn a_file_that_is_no_text_or_too_large() {
    assert_eq!(Config::read(b"uses: \xb0\xa1"), Err(ConfigError::NotText));
    let mut text = b"uses: avcs:notes/1\n#".to_vec();
    text.resize(MOST_BYTES, b' ');
    assert!(Config::read(&text).is_ok());
    text.push(b' ');
    assert_eq!(Config::read(&text), Err(ConfigError::TooLarge));
}

#[test]
fn no_text_makes_it_panic() {
    let parts = [
        "jobs",
        ":",
        " ",
        "\n",
        "  ",
        "- ",
        "[",
        "]",
        "{",
        "}",
        "a",
        "'",
        "\"",
        "|",
        ">",
        "#",
        "&x",
        "*x",
        "!t",
        "---",
        "...",
        ",",
        "?",
        "\t",
        "\r",
        "~",
        "commands",
        "%YAML 1.2",
        "\\",
        "é",
        "\u{feff}",
        "\0",
    ];
    let mut seed = 7u32;
    for _ in 0..20_000 {
        let mut text = String::new();
        for _ in 0..12 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            text += parts[(seed >> 16) as usize % parts.len()];
        }
        let _ = Config::read(text.as_bytes());
    }
}
