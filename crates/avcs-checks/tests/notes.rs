//! The check for repositories of notes. What these tests expect may not change: other rules need
//! another name.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use avcs_checks::ProblemKind::{self, MergeMarks, MissingTarget, NotText, OutsideTarget, TooLarge};
use avcs_checks::{Entry, MOST_NOTE_BYTES, NOTES, Notes, Problems, check_notes};

/// A content that begins with `->` is a symbolic link.
fn problems_without(skip: &[&str], files: &[(&str, &[u8])]) -> Problems {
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
    let read = |path: &str| Ok::<_, ()>(Some(contents[path].to_vec()));
    check_notes(&entries, &options, read).unwrap()
}

/// What is wrong, as path, line and kind.
fn check_without(skip: &[&str], files: &[(&str, &[u8])]) -> Vec<(String, usize, ProblemKind)> {
    let problems = problems_without(skip, files);
    assert_eq!(problems.more, 0);
    problems
        .first
        .into_iter()
        .map(|p| (p.path, p.line, p.kind))
        .collect()
}

fn check(files: &[(&str, &[u8])]) -> Vec<(String, usize, ProblemKind)> {
    check_without(&[], files)
}

/// What is wrong in `notes/a.md`, next to a few other files.
fn problems_in(text: &str) -> Problems {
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
    problems_without(&[], files)
}

fn wrong_in(text: &str) -> Vec<(usize, ProblemKind)> {
    let Problems { first, more } = problems_in(text);
    assert_eq!(more, 0);
    first.into_iter().map(|p| (p.line, p.kind)).collect()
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
    let text = "[1](b.md) [2](./b.md) [3](../top.md) [4](.././top.md) [5](in/d.md) [6](in) [7](in/) [8](..)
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
        "../away/x",
        "../root/passwd",
        "%2e%2e/%2e%2e/x",
    ] {
        let outside = OutsideTarget(target.to_owned());
        assert_eq!(wrong_in(&format!("[a]({target})")), [(1, outside)]);
    }
}

#[test]
fn links_with_a_slash_and_html_are_not_looked_at() {
    let text = "[a](/no.md) [b](/../x) ![c](/no.png) [d](/%FF) [e](%2Fno.md) [f](%2F%FF)
<img src=\"no.png\"> <a href=\"../../x\">y</a>

<p><a href=\"no.md\">z</a></p>";
    assert_eq!(wrong_in(text), []);
}

#[test]
fn a_line_break_of_a_carriage_return_alone_is_one_as_well() {
    // The marks are found, and told at the line they are shown at.
    let marks = "a\r<<<<<<< ours\r=======\rc\r>>>>>>> theirs\r";
    assert_eq!(
        check(&[("a.txt", marks.as_bytes())]),
        [("a.txt".to_owned(), 2, MergeMarks)]
    );
    // The lines of links are counted as they are shown.
    let text = "[a](no.md)\r[b](no2.md)\r";
    assert_eq!(
        wrong_in(text),
        [(1, missing("no.md")), (2, missing("no2.md"))]
    );
    // A NUL after such line breaks is told at its line.
    assert_eq!(
        check(&[("a.md", b"a\ra\n\rb\0")]),
        [("a.md".to_owned(), 4, NotText)]
    );
}

#[test]
fn a_frontmatter_at_the_top_is_not_looked_at_for_links() {
    // Nothing in it is a link, and the last line may be dots, with blanks and tabs at the ends.
    let text = "---\ntitle: \"[a](no.md)\"\n---\n\n[b](no2.md)\n";
    assert_eq!(wrong_in(text), [(5, missing("no2.md"))]);
    let text = "--- \t\ntitle: '[a](no.md)'\n...\t \n\n[b](no2.md)\n";
    assert_eq!(wrong_in(text), [(5, missing("no2.md"))]);
    // Without the last line it is a note like any other.
    let text = "---\ntitle: \"[a](no.md)\"\n";
    assert_eq!(wrong_in(text), [(2, missing("no.md"))]);
    // What it has does not change how the rest is read.
    let text = "---\na: |\n  ```\n---\n[b](no.md)\n";
    assert_eq!(wrong_in(text), [(5, missing("no.md"))]);
    let text = "---\r\na: b\r\n---\r\n[b](no.md)\r\n";
    assert_eq!(wrong_in(text), [(4, missing("no.md"))]);
    let text = "---\ra: '[a](no.md)'\r---\r[b](no2.md)\r";
    assert_eq!(wrong_in(text), [(4, missing("no2.md"))]);
    for first in ["----", " ---", "--- a", "...", ""] {
        let text = format!("{first}\n[a](no.md)\n---\n");
        assert_eq!(wrong_in(&text), [(2, missing("no.md"))], "{first}");
    }
    // A pair of `---` in the middle is no frontmatter.
    let text = "a\n---\n[b](no.md)\n---\n";
    assert_eq!(wrong_in(text), [(3, missing("no.md"))]);
    for around in ["---", "+++"] {
        let text = format!("a\n\n{around}\n[b](no.md)\n{around}\n");
        assert_eq!(wrong_in(&text), [(4, missing("no.md"))], "{around}");
    }
}

#[test]
fn a_line_at_the_top_with_a_blank_one_after_it_begins_no_frontmatter() {
    for end in ["\n", "\r", "\r\n"] {
        for blank in ["", " ", "\t "] {
            for last in ["---", "..."] {
                let lines = ["---", blank, "[a](no.md)", "", last, "[b](no2.md)", ""];
                let expected = [(3, missing("no.md")), (6, missing("no2.md"))];
                assert_eq!(wrong_in(&lines.join(end)), expected, "{lines:?} {end:?}");
            }
        }
        // A blank line further down is a part of it.
        let lines = [
            "---",
            "a: b",
            "",
            "c: '[a](no.md)'",
            "---",
            "[b](no2.md)",
            "",
        ];
        let expected = [(6, missing("no2.md"))];
        assert_eq!(wrong_in(&lines.join(end)), expected, "{end:?}");
    }
}

#[test]
fn a_byte_order_mark_at_the_top_is_as_if_it_were_not_there() {
    for end in ["\n", "\r", "\r\n"] {
        // The code that does not end in the frontmatter hides nothing after it.
        let front = [
            "---",
            "a: '[a](no.md)'",
            "b: |",
            "  ```",
            "---",
            "[b](no2.md)",
            "",
        ];
        let blank = ["---", "", "[a](no.md)", "---", "[b](no2.md)", ""];
        let marks = ["<<<<<<< a", "[a](no.md)", "=======", ">>>>>>> b", ""];
        let cases: [(&[&str], &[_]); 3] = [
            (&front, &[(6, missing("no2.md"))]),
            (&blank, &[(3, missing("no.md")), (5, missing("no2.md"))]),
            (&marks, &[(1, MergeMarks), (2, missing("no.md"))]),
        ];
        for (lines, expected) in cases {
            let text = lines.join(end);
            assert_eq!(wrong_in(&text), expected, "{text:?}");
            assert_eq!(wrong_in(&format!("\u{feff}{text}")), expected, "{text:?}");
        }
    }
    // Only one is, and only at the top.
    for text in [
        "\u{feff}\u{feff}---\n[a](no.md)\n---\n",
        "---\u{feff}\n[a](no.md)\n---\n",
    ] {
        assert_eq!(wrong_in(text), [(2, missing("no.md"))], "{text:?}");
    }
    assert_eq!(
        check(&[("a.md", b"\xef\xbb\xbfa\n\0")]),
        [("a.md".to_owned(), 2, NotText)]
    );
}

#[test]
fn names_of_notes_in_large_letters() {
    let files: &[(&str, &[u8])] = &[
        ("A.MD", b"[a](no.md)"),
        ("A.TXT", b"\xb0\xa1"),
        ("B.Markdown", b"\n[a](no.md)"),
        ("C.TXT", b"[a](no.md)"),
        ("md", b"\xb0\xa1"),
        ("메md", b"\xb0\xa1"),
    ];
    let expected = [
        ("A.MD".to_owned(), 1, missing("no.md")),
        ("A.TXT".to_owned(), 1, NotText),
        ("B.Markdown".to_owned(), 2, missing("no.md")),
    ];
    assert_eq!(check(files), expected);
}

#[test]
fn a_note_that_is_too_large() {
    let mut text = vec![b'a'; MOST_NOTE_BYTES - 1];
    text.push(0);
    assert_eq!(MOST_NOTE_BYTES, 16 << 20);
    assert_eq!(check(&[("a.md", &text)]), [("a.md".to_owned(), 1, NotText)]);
    text.push(b'a');
    let too_large = [("a.md".to_owned(), 1, TooLarge)];
    assert_eq!(check(&[("a.md", &text)]), too_large);
    assert_eq!(check_without(&["a.md"], &[("a.md", &text)]), []);
    // Whoever reads it may stop before the end.
    let files = BTreeMap::from([("a.md".to_owned(), Entry::File)]);
    let problems = check_notes(&files, &Notes::default(), |_| Ok::<_, ()>(None)).unwrap();
    assert_eq!(problems.first[0].kind, TooLarge);
}

#[test]
fn only_the_first_thousand_problems_are_kept() {
    let of = |n| problems_without(&[], &[("a.md", "[a](no.md)\n".repeat(n).as_bytes())]);
    let all = of(1000);
    assert_eq!((all.first.len(), all.more), (1000, 0));
    let more = of(1001);
    assert_eq!((more.first, more.more), (all.first, 1));
    let files: &[(&str, &[u8])] = &[("a.md", &b"[a](b)\n".repeat(999)), ("b.txt", b"\0")];
    let two = problems_without(&[], &[files[0], files[1], ("c.txt", b"\0")]);
    assert_eq!((two.first.len(), two.more), (1000, 1));
    assert_eq!(two.first[999].path, "b.txt");
}

#[test]
fn a_problem_is_told_without_acting_on_the_terminal() {
    let long = "a".repeat(201);
    let text = format!("[a](<no\u{202e}\u{9b}.md>) [b]({long})");
    let problems = problems_without(&[], &[("x\u{1b}.md", text.as_bytes())]).first;
    assert_eq!(
        problems[0].to_string(),
        r"x\u001b.md:1: `no\u202e\u009b.md` is not there"
    );
    assert_eq!(problems[1].kind, missing(&format!("{}…", &long[1..])));
    let out = check(&[("a.md", "[a](<../\u{202e}>)".as_bytes())]);
    assert_eq!(out[0].2, OutsideTarget(r"../\u202e".to_owned()));
}

#[test]
fn many_links_through_symbolic_links_with_many_names() {
    // Each goes down and up 600 times before it leads to the next.
    let far = "d/../".repeat(600);
    let links: Vec<_> = (0..39)
        .map(|n| (format!("l{n}"), format!("->{far}l{}", n + 1)))
        .collect();
    let text = "[a](l0/x.md)\n".repeat(10_000);
    let mut files: Vec<(&str, &[u8])> =
        vec![("a.md", text.as_bytes()), ("d/x", b""), ("l39/x.md", b"")];
    files.extend(links.iter().map(|(p, c)| (p.as_str(), c.as_bytes())));
    let began = Instant::now();
    assert_eq!(check(&files), []);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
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
    let read = |_: &str| Err::<Option<Vec<u8>>, _>("gone");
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
        problems_in(text);
        println!("{:?} {:?}", &text[..8], one.elapsed());
    }
    assert!(
        began.elapsed() < Duration::from_secs(60),
        "{:?}",
        began.elapsed()
    );
}
