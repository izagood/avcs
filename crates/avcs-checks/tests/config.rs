//! Reading `avcs-ci.yml`.

use std::collections::BTreeMap;
use std::time::Duration;

use avcs_checks::{
    Command, Config, ConfigError, DEFAULT_TIMEOUT, Entry, Job, MOST_BYTES, Notes, Pretest,
    Resources,
};

fn read(text: &str) -> Config {
    let reading = Config::read(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"));
    assert_eq!(reading.unused, [], "{text}");
    reading.config
}

/// The keys that are allowed but not used, with their lines.
fn unused(text: &str) -> Vec<(usize, &'static str)> {
    let reading = Config::read(text.as_bytes()).unwrap_or_else(|e| panic!("{e}\n{text}"));
    reading.unused.iter().map(|u| (u.line, u.key)).collect()
}

fn run(run: &str) -> Command {
    Command {
        name: None,
        run: run.to_owned(),
    }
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
        [run("cargo build --locked"), run("cargo test\ncargo doc\n")]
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
    for line in ["input: [src]", "resources: {request: {cpu: 1}}"] {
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
    wrong("jobs: {a: {commands: [{name: x}]}}");
    wrong("jobs: {a: {commands: [{name: '', run: x}]}}");
    wrong("jobs: {a: {commands: [{name: x, run: x, shell: x}]}}");
    wrong("jobs: {a: {commands: [{name: x, run: ''}, y]}}");
}

#[test]
fn a_command_can_have_a_name() {
    let config = read("jobs: {a: {commands: [{name: Unit tests, run: cargo test}, x]}}");
    let named = Command {
        name: Some("Unit tests".into()),
        run: "cargo test".into(),
    };
    assert_eq!(config.jobs[0].commands, [named, run("x")]);
}

#[test]
fn keys_of_an_older_avcshub() {
    let old = "on: [object.push, schedule]
schedule: '0 3 * * *'
jobs:
  a:
    check: unit
    commands: [x]
";
    assert_eq!(unused(old), [(1, "on"), (2, "schedule"), (5, "check")]);
    let config = |text: &str| Config::read(text.as_bytes()).unwrap().config;
    let plain = "jobs: {a: {commands: [x]}}";
    assert_eq!(config(old), read(plain));
    let on = |on: &str| format!("{plain}\non: {on}");
    assert_eq!(
        config(&on("[proposal]")),
        config(&on("[object.push, manual]"))
    );
    // It ran only when somebody asked for it.
    for not in ["[manual]", "[schedule]", "[manual, schedule]", "[]"] {
        let (line, what) = wrong(&on(not));
        assert_eq!(line, 2);
        assert!(what.contains("did not run with every change"), "{what}");
    }
    for not in ["object.push", "[object.push, push]", "{object.push: 1}", ""] {
        assert_eq!(wrong(&on(not)).0, 2, "{not}");
    }
    assert_eq!(wrong(&format!("{plain}\nschedule: [x]")).0, 2);
    assert_eq!(wrong(&job_with("check: [x]")).0, 4);
    for (key, why) in [
        ("artifacts: [out]", "keeps no files"),
        ("environment: production", "does not deploy"),
        ("k8s: {nodeSelector: {disk: ssd}}", "the runner decides"),
    ] {
        let (line, what) = wrong(&job_with(key));
        assert_eq!(line, 4);
        assert!(what.contains(why), "{what}");
    }
    let (_, what) = wrong(&format!("{plain}\nzones: {{x: [a]}}"));
    assert!(what.contains("not supported yet"), "{what}");
}

#[test]
fn paths_name_files_and_only_tests_can_have_patterns() {
    for path in ["src/**", "a?.rs", "a[b]"] {
        assert_eq!(wrong(&job_with(&format!("inputs: ['{path}']"))).0, 4);
        wrong(&format!("uses: avcs:notes/1\nnotes: {{skip: ['{path}']}}"));
    }
    for path in ["src/**/*.rs", "a?.rs", "[id].ts"] {
        let (line, what) = wrong(&format!(
            "jobs: {{a: {{commands: [x]}}}}\ntests: ['{path}']"
        ));
        assert_eq!(line, 2);
        assert!(what.contains("without `?`, `[` and `**`"), "{what}");
    }
    let config = read("jobs: {a: {commands: [x]}}\ntests: ['*_test.*', 'src/*.rs', test/]");
    assert_eq!(config.tests.unwrap(), ["*_test.*", "src/*.rs", "test/"]);
}

#[test]
fn as_many_as_there_can_be() {
    let is_read = |text: &str| match Config::read(text.as_bytes()) {
        Ok(_) => true,
        Err(ConfigError::At { .. }) => false,
        Err(e) => panic!("{e}"),
    };
    let list = |n: usize, name: &str| {
        let all: Vec<_> = (0..n).map(|n| format!("{name}{n}")).collect();
        all.join(", ")
    };
    let jobs = |n| {
        let one = |n| format!("  j{n}: {{commands: [x]}}\n");
        format!("jobs:\n{}", (0..n).map(one).collect::<String>())
    };
    assert!(is_read(&jobs(100)) && !is_read(&jobs(101)));
    // In two jobs together.
    let commands = |n: usize| {
        let (a, b) = (list(400, "x"), list(n - 400, "x"));
        format!("jobs: {{a: {{commands: [{a}]}}, b: {{commands: [{b}]}}}}")
    };
    assert!(is_read(&commands(1000)) && !is_read(&commands(1001)));
    // 50 jobs need the first 20 each, and the last one what is over.
    let needs = |over: usize| {
        let first: String = (0..20)
            .map(|n| format!("  j{n}: {{commands: [x]}}\n"))
            .collect();
        let all = list(20, "j");
        let one = |n| format!("  k{n}: {{commands: [x], needs: [{all}]}}\n");
        let rest: String = (0..50).map(one).collect();
        format!(
            "jobs:\n{first}{rest}  l: {{commands: [x], needs: [{}]}}\n",
            list(over, "j")
        )
    };
    assert!(is_read(&needs(0)) && !is_read(&needs(1)));
    for key in ["inputs", "tests", "skip"] {
        let paths = |n| {
            let paths = list(n, "p");
            match key {
                "inputs" => job_with(&format!("inputs: [{paths}]")),
                "tests" => format!("jobs: {{a: {{commands: [x]}}}}\ntests: [{paths}]"),
                _ => format!("uses: avcs:notes/1\nnotes: {{skip: [{paths}]}}"),
            }
        };
        assert!(is_read(&paths(1000)) && !is_read(&paths(1001)), "{key}");
    }
    for key in ["limits", "requests"] {
        let amounts = |n| {
            let all: Vec<_> = (0..n).map(|n| format!("r{n}: 1")).collect();
            job_with(&format!("resources: {{{key}: {{{}}}}}", all.join(", ")))
        };
        assert!(is_read(&amounts(20)) && !is_read(&amounts(21)), "{key}");
    }
    let hours = |time: &str| is_read(&job_with(&format!("timeout: {time}")));
    assert!(hours("24h") && hours("1440m") && hours("86400s"));
    assert!(!hours("25h") && !hours("1441m") && !hours("86401s"));
}

#[test]
fn names_of_jobs_commands_and_runners() {
    let job = |name: &str| format!("jobs: {{\"{name}\": {{commands: [x]}}}}");
    let command = |name: &str| format!("jobs: {{a: {{commands: [{{name: \"{name}\", run: x}}]}}}}");
    let runner = |name: &str| job_with(&format!("runs-on: \"{name}\""));
    let long = "가".repeat(33) + "a";
    assert_eq!(long.len(), 100);
    for with in [&job as &dyn Fn(&str) -> String, &command, &runner] {
        read(&with(&long));
        read(&with("Unit tests (메모)"));
        for not in [
            &*format!("{long}b"),
            "a\\nb",
            "\\x7f",
            "\\x85",
            "\\e[2J",
            "",
            " ",
        ] {
            wrong(&with(not));
        }
    }
    let (_, what) = wrong(&job("avcs:notes/1"));
    assert!(what.contains("jobs of avcs"), "{what}");
}

#[test]
fn what_is_asked_of_the_machine() {
    let with = |name: &str, amount: &str| {
        job_with(&format!(
            "resources: {{limits: {{\"{name}\": \"{amount}\"}}}}"
        ))
    };
    let long = "a".repeat(100);
    for name in ["nvidia.com/gpu", "cpu", "0-a_b", &long] {
        read(&with(name, "1"));
    }
    for name in [
        "--privileged",
        "",
        ".a",
        "a b",
        "a=b",
        "가",
        "a\\n",
        &format!("{long}a"),
    ] {
        wrong(&with(name, "1"));
    }
    let long = "1".repeat(100);
    for amount in ["512Mi", "0.5", "2", &long] {
        read(&with("cpu", amount));
    }
    for amount in [
        "-1",
        "1 2",
        "1\\n",
        "",
        "Mi",
        ".5",
        "1,5",
        "１",
        &format!("{long}1"),
    ] {
        wrong(&with("cpu", amount));
    }
}

#[test]
fn variables_of_the_runner_cannot_be_set() {
    for text in [
        job_with("env: {AVCS_CI_JOB: x}"),
        "env: {AVCS_CI_: x}".into(),
    ] {
        let (_, what) = wrong(&text);
        assert!(what.contains("for the runner"), "{what}");
    }
    read(&job_with("env: {AVCS_SERVER_DATA: x, AVCS_CI: x}"));
}

#[test]
fn a_key_is_told_without_acting_on_the_terminal() {
    let what = |key: &str| wrong(&format!("\"{key}\": 1")).1;
    assert_eq!(what("a\\u202eb\\e[2J"), r"`a\u202eb\u001b[2J` is not known");
    let long = "a".repeat(200);
    assert_eq!(what(&long), format!("`{long}` is not known"));
    assert_eq!(what(&format!("{long}b")), format!("`{long}…` is not known"));
    for text in [
        "\"\\e\": 1\n\"\\e\": 2",
        "jobs: {a: {\"\\e\": 1}}",
        "jobs: {a: {commands: [{\"\\e\": 1}]}}",
        "jobs: {a: {resources: {\"\\e\": 1}}}",
        "notes: {\"\\e\": 1}",
        "jobs: {\"\\u202e\": x}",
        "jobs: {\"\\u202e\": {}, b: {commands: [x]}}",
        "jobs: {\"\\u202e\": {commands: [x], needs: [b]}}",
        "jobs: {\"\\u202e\": {commands: [x], needs: [\"\\u202e\"]}}",
    ] {
        let (_, what) = wrong(text);
        assert!(what.contains(r"\u"), "{what}");
        assert!(!what.contains(['\u{1b}', '\u{202e}']), "{what}");
    }
}

#[test]
fn the_config_has_to_be_a_file() {
    let is_in = |files: &[(&str, Entry)]| {
        let own = |(path, entry): &(&str, Entry)| ((*path).to_owned(), entry.clone());
        Config::is_in(&files.iter().map(own).collect())
    };
    assert_eq!(is_in(&[("avcs-ci.yml", Entry::File)]), Ok(true));
    assert_eq!(is_in(&[]), Ok(false));
    let others = [
        ("a/avcs-ci.yml", Entry::File),
        ("avcs-ci.yml.bak", Entry::File),
    ];
    assert_eq!(is_in(&others), Ok(false));
    let link = ("avcs-ci.yml", Entry::Link("ci/real.yml".into()));
    let real = ("ci/real.yml", Entry::File);
    assert_eq!(is_in(&[link, real]), Err(ConfigError::NotFile));
    let folder = ("avcs-ci.yml/a", Entry::File);
    assert_eq!(is_in(&[folder]), Err(ConfigError::NotFile));
}

/// One config with each form of YAML, so that another version of the parser cannot change what is
/// read without being seen. What this test expects may not change.
#[test]
fn a_fixed_example() {
    let text = "%YAML 1.2
---
# A comment.
env: {A: 1.0, B: 0x1F, C: yes, D: 1_000, E: 'it''s', F: \"\\t\\u00e9\\x41\", G: \"~\", H: a#b} # one
\"tests\" :
- test/
-   'x y/*.rs'
jobs:
  plain:
    commands:
    - one
      two

      three
    - a: b
  blocks:
    commands:
      - |
        a
          b

        # c
      - |-
        d

      - |+
        e

      - >
        f
        g

        h
          i
        j
      - >2-
          k
        l
      - \"m
        n \\
        o\"
      - 'p

        q'
    ? timeout
    : 90s
    runs-on:
      - 007
"
    .replace("    - a: b\n", "    - 'a: b'\n");
    let job = |name: &str, commands: &[&str]| Job {
        name: name.into(),
        image: None,
        commands: commands.iter().copied().map(run).collect(),
        needs: Vec::new(),
        runs_on: None,
        timeout: DEFAULT_TIMEOUT,
        network: false,
        inputs: None,
        env: BTreeMap::new(),
        resources: Resources::default(),
    };
    let blocks = [
        "a\n  b\n\n# c\n",
        "d",
        "e\n\n",
        "f g\nh\n  i\nj\n",
        "  k\nl",
        "m n o",
        "p\nq",
    ];
    let expected = Config {
        notes: None,
        jobs: vec![
            job("plain", &["one two\nthree", "a: b"]),
            Job {
                timeout: Duration::from_secs(90),
                runs_on: Some("007".into()),
                ..job("blocks", &blocks)
            },
        ],
        env: map(&[
            ("A", "1.0"),
            ("B", "0x1F"),
            ("C", "yes"),
            ("D", "1_000"),
            ("E", "it's"),
            ("F", "\t\u{e9}A"),
            ("G", "~"),
            ("H", "a#b"),
        ]),
        tests: Some(vec!["test/".into(), "x y/*.rs".into()]),
        retry: false,
        pretest: Pretest::Affected,
    };
    assert_eq!(read(&text), expected);
    assert_eq!(read(&text.replace('\n', "\r\n")), expected);
}

/// What is no config, and the line that is told.
#[test]
fn fixed_examples_of_what_is_refused() {
    for (text, line) in [
        ("jobs:\n\ta: 1", 2),
        ("jobs:\n  a: 1\n b: 2", 3),
        ("env: {A: 'x\n\n", 1),
        ("env: {A: \"\\q\"}", 1),
        ("a: b: c", 1),
        ("env:\n  A: @x", 2),
        ("env:\n  A: `x`", 2),
        ("env:\n  A: %x", 2),
        ("env:\n  <<: {A: x}", 2),
        ("env:\n  A: x\n  A: y", 3),
        ("...\na", 2),
    ] {
        assert_eq!(wrong(text).0, line, "{text}");
    }
}

#[test]
fn a_value_is_not_in_the_error() {
    for line in [
        "env: {A-B: hunter2}",
        "image: hunter2 x",
        "network: hunter2",
        "env: hunter2",
        "resources: {limits: {cpu: hunter2 x}}",
        "runs-on: \"hunter2\\n\"",
        "timeout: hunter2",
        "inputs: [hunter2*]",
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
