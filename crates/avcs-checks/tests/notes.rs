//! The check for repositories of notes. What these tests expect may not change: other rules need
//! another name.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use avcs_checks::ProblemKind::{self, MergeMarks, MissingTarget, NotText, OutsideTarget};
use avcs_checks::{Entry, NOTES, Notes, check_notes};

/// What is wrong, as path, line and kind. A content that begins with `->` is a symbolic link.
fn check_without(skip: &[&str], files: &[(&str, &[u8])]) -> Vec<(String, usize, ProblemKind)> {
    let contents: BTreeMap<_, _> = files.iter().copied().collect();
    let entry = |content: &[u8]| match content.strip_prefix(b"->") {
        Some(target) => Entry::Link(String::from_utf8(target.to_vec()).unwrap()),
        None => Entry::File,
    };
    let entries = files
        .iter()
        .map(|(p, c)| ((*p).to_owned(), entry(c)))
        .collect();
    let options = Notes {
        skip: skip.iter().map(|&s| s.to_owned()).collect(),
    };
    let read = |path: &str| Ok::<_, ()>(contents[path].to_vec());
    let problems = check_notes(&entries, &options, read).unwrap();
    problems
        .into_iter()
        .map(|p| (p.path, p.line, p.kind))
        .collect()
}

fn check(files: &[(&str, &[u8])]) -> Vec<(String, usize, ProblemKind)> {
    check_without(&[], files)
}

/// The targets that are wrong in `notes/a.md`, next to a few other files.
fn wrong_in(text: &str) -> Vec<(usize, ProblemKind)> {
    let files: &[(&str, &[u8])] = &[
        ("notes/a.md", text.as_bytes()),
        ("notes/b.md", b""),
        ("notes/with space.md", b""),
        ("notes/메모.md", b""),
        ("notes/c(1).md", b""),
        ("notes/in/d.md", b""),
        ("top.md", b""),
        ("img/x.png", b"\0"),
        ("to-img", b"->img"),
        ("notes/up", b"->../img"),
        ("away", b"->../elsewhere"),
        ("root", b"->/etc"),
        ("loop", b"->loop"),
        ("notes/last", b"->gone.md"),
    ];
    check(files)
        .into_iter()
        .map(|(_, line, kind)| (line, kind))
        .collect()
}

fn missing(target: &str) -> ProblemKind {
    MissingTarget(target.to_owned())
}

#[test]
fn notes_in_order_and_not() {
    assert_eq!(NOTES, "avcs:notes/1");
    let cp949 = b"ok\n\xb0\xa1\xb3\xaa";
    let marks = b"a\n<<<<<<< ours\nb\n=======\nc\n>>>>>>> theirs\n";
    let files: &[(&str, &[u8])] = &[
        ("a.md", "# 메모\n\n[나](b.md)\n".as_bytes()),
        ("b.md", b"Title\n=======\n\ntext\n"),
        ("cp949.txt", cp949),
        ("marks.markdown", marks),
        ("nul.md", b"a\n\nb\0"),
        ("other.bin", cp949),
        ("other.rs", marks),
    ];
    let expected = [
        ("cp949.txt".to_owned(), 2, NotText),
        ("marks.markdown".to_owned(), 2, MergeMarks),
        ("nul.md".to_owned(), 3, NotText),
    ];
    assert_eq!(check(files), expected);
    assert_eq!(check(&[]), []);
}

#[test]
fn marks_count_only_together_and_in_order() {
    let is_wrong = |text: &str| !check(&[("a.txt", text.as_bytes())]).is_empty();
    assert!(is_wrong("<<<<<<<\n=======\n>>>>>>>"));
    assert!(is_wrong(
        "<<<<<<< a\r\n||||||| b\r\n=======\r\n>>>>>>> c\r\n"
    ));
    assert!(is_wrong("=======\n<<<<<<<\nx\n=======\n>>>>>>>\n"));
    assert!(!is_wrong("=======\n"));
    assert!(!is_wrong("<<<<<<<\n>>>>>>>\n"));
    assert!(!is_wrong("=======\n<<<<<<<\n>>>>>>>\n"));
    assert!(!is_wrong(">>>>>>>\n=======\n<<<<<<<\n"));
    assert!(!is_wrong(" <<<<<<<\n =======\n >>>>>>>\n"));
    assert!(!is_wrong("<<<<<<\n======\n>>>>>>\n"));
    // Text that explains them has to be skipped by name.
    assert!(is_wrong("```\n<<<<<<<\n=======\n>>>>>>>\n```\n"));
}

#[test]
fn a_deleted_note_that_another_one_leads_to() {
    let other: (&str, &[u8]) = ("notes/b.md", b"see\n\n- [a](../a.md#top)\n");
    assert_eq!(check(&[("a.md", b""), other]), []);
    let expected = [("notes/b.md".to_owned(), 3, missing("../a.md#top"))];
    assert_eq!(check(&[other]), expected);
}

#[test]
fn addresses_are_not_looked_for() {
    let text = "[a](https://no.such.example/x.md) ![i](http://no.such.example/i.png)
<https://no.such.example> <who@no.such.example> [m](mailto:who@no.such.example)
[p](//no.such.example/x) [h](#no-heading) [t](tel:1) [e]() [q](?a=b)";
    assert_eq!(wrong_in(text), []);
}

#[test]
fn links_that_lead_somewhere() {
    let text = "[1](b.md) [2](./b.md) [3](../top.md) [4](/top.md) [5](in/d.md) [6](in) [7](in/) [8](..)
[9](with%20space.md) [10](<with space.md>) [11](메모.md) [12](%EB%A9%94%EB%AA%A8.md) [13](c(1).md)
[14](b.md#part) [15](b.md?raw=true) [16](b.md \"title\") ![17](../img/x.png) [18](.) [19](../notes/a.md)
[20](../to-img/x.png) [21](up/x.png) [22](up) [23](last) [24](in/../b.md) [![25](../img/x.png)](b.md)
[26][ref] [ref] [ref][]

[ref]: b.md";
    assert_eq!(wrong_in(text), []);
}

#[test]
fn links_that_lead_nowhere() {
    let cases = [
        "B.md",
        "b.MD",
        "in/D.md",
        "b",
        "b.md/",
        "b.md/x",
        "b.md/../a.md",
        "in/none.md",
        "none/../b.md",
        "b%2.md",
        "%FF.md",
        "../to-img/y.png",
        "last/x",
        "../loop/x",
        "../in/d.md",
    ];
    for target in cases {
        assert_eq!(
            wrong_in(&format!("\n[a]({target})")),
            [(2, missing(target))]
        );
        assert_eq!(wrong_in(&format!("![a]({target})")), [(1, missing(target))]);
    }
    for target in [
        "../../x.md",
        "../..",
        "/../x",
        "../away/x",
        "../root/passwd",
        "%2e%2e/%2e%2e/x",
    ] {
        let outside = OutsideTarget(target.to_owned());
        assert_eq!(wrong_in(&format!("[a]({target})")), [(1, outside)]);
    }
}

#[test]
fn a_path_goes_through_forty_links_at_most() {
    let links: Vec<_> = (0..41)
        .map(|n| (format!("l{n}"), format!("->l{}", n + 1)))
        .collect();
    let mut files: Vec<(&str, &[u8])> = vec![("l41/x.md", b""), ("a.md", b"[a](l1/x.md)")];
    files.extend(links.iter().map(|(p, c)| (p.as_str(), c.as_bytes())));
    assert_eq!(check(&files), []);
    files[1].1 = b"[a](l0/x.md)";
    assert_eq!(check(&files), [("a.md".to_owned(), 1, missing("l0/x.md"))]);
}

#[test]
fn problems_are_in_the_order_of_the_lines() {
    let text = "a[^n]\n\n[^n]: [a](1.md)\n\n[b](2.md)\n";
    assert_eq!(wrong_in(text), [(3, missing("1.md")), (5, missing("2.md"))]);
}

#[test]
fn what_is_no_link_in_markdown() {
    let text = "`[a](no.md)` ``[a](no.md)`` [[no]] [[no.md]] \\[a](no.md) [a] (no.md) [no][no]

    [a](no.md)

```md
[a](no.md)
```

~~~
![a](no.png)
~~~

<!-- [a](no.md) -->

[unused]: no.md

A note.[^1]

[^1]: no.md";
    assert_eq!(wrong_in(text), []);
    // In a file of plain text nothing is a link.
    assert_eq!(check(&[("a.txt", b"[a](no.md)")]), []);
}

/// One text with each form, so that another version of the parser cannot change what is found
/// without being seen.
#[test]
fn a_fixed_example() {
    let text = "---
title: \"[a](no0.md)\"
---
# [h](no1.md)

> - [q](no2.md)
>   ![i](no3.png \"t\")

| a | b |
|---|---|
| [c](no4.md) | `[d](no5.md)` |

[a
b](no6.md) *[e](no7.md)* [f][r] [r]
[g](<no 9.md>) [&amp;](no&amp;10.md) [s](no\\_11.md) [![x](no12.png)](no13.md)

A note[^n] and [after](no15.md).

[^n]: with [a link](no14.md)

[r]: no8.md 'title'
";
    let target_of = |(line, kind)| match kind {
        MissingTarget(target) => (line, target),
        other => panic!("{other:?}"),
    };
    let found: Vec<_> = wrong_in(text).into_iter().map(target_of).collect();
    let expected = [
        (4, "no1.md"),
        (6, "no2.md"),
        (7, "no3.png"),
        (11, "no4.md"),
        (13, "no6.md"),
        (14, "no7.md"),
        (14, "no8.md"),
        (14, "no8.md"),
        (15, "no 9.md"),
        (15, "no&10.md"),
        (15, "no_11.md"),
        (15, "no13.md"),
        (15, "no12.png"),
        (17, "no15.md"),
        (19, "no14.md"),
    ];
    assert_eq!(
        found,
        expected.map(|(line, target)| (line, target.to_owned()))
    );
}

#[test]
fn skipped_files_are_not_looked_at_but_are_there() {
    let marks = b"<<<<<<<\n=======\n>>>>>>>\n";
    let files: &[(&str, &[u8])] = &[
        ("a.md", b"[x](old/x.md)"),
        ("old/in/y.txt", marks),
        ("old/x.md", marks),
        ("older/z.md", marks),
    ];
    let left = [("older/z.md".to_owned(), 1, MergeMarks)];
    assert_eq!(check_without(&["old/"], files), left);
    assert_eq!(check_without(&["old", "gone.md"], files), left);
    assert_eq!(check_without(&["old/x.md"], files).len(), 2);
    assert_eq!(check_without(&["old", "older/z.md"], files), []);
}

#[test]
fn a_content_that_cannot_be_read_is_no_problem_of_the_notes() {
    let files = BTreeMap::from([("a.md".to_owned(), Entry::File)]);
    let read = |_: &str| Err("gone");
    assert_eq!(check_notes(&files, &Notes::default(), read), Err("gone"));
}

#[test]
fn long_notes_take_no_longer_than_they_are() {
    let began = Instant::now();
    let texts = [
        "[a](b.md) ".repeat(100_000),
        "[a](no.md)\n".repeat(100_000),
        "[".repeat(200_000),
        "[a](".repeat(100_000),
        "![".repeat(100_000),
        "[a][".repeat(100_000),
        "`".repeat(200_000),
        "*a_ ".repeat(100_000),
        "> ".repeat(50_000),
        "<!--".repeat(50_000),
        format!("[a]({})", "in/../".repeat(100_000)),
        "<<<<<<<\n".repeat(100_000),
    ];
    for text in &texts {
        let one = Instant::now();
        wrong_in(text);
        println!("{:?} {:?}", &text[..8], one.elapsed());
    }
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "{:?}",
        began.elapsed()
    );
}
