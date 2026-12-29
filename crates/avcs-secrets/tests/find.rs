//! What is found in files and records, and that no value is shown.
//!
//! Every key here is made up, and put together while the test runs.

use avcs_core::Value;
use avcs_secrets::{Found, HIDDEN, NoReason, Pass, Why, hide, in_bytes, in_record, not_passed};

/// `len` characters of `alphabet` in no order, always the same for one `seed`.
fn made(seed: u64, alphabet: &[u8], len: usize) -> String {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        char::from(alphabet[(state >> 33) as usize % alphabet.len()])
    };
    (0..len).map(next).collect()
}

const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const HEX: &[u8] = b"0123456789abcdef";

fn token() -> String {
    ["gh", "p_", &made(1, ALNUM, 36)].concat()
}

fn why(text: &str) -> Vec<Why> {
    in_bytes(text.as_bytes())
        .iter()
        .map(|one| one.why)
        .collect()
}

#[track_caller]
fn is_key(text: &str, value: &str) {
    let found = in_bytes(text.as_bytes());
    let [one] = &found[..] else {
        panic!("{} found", found.len());
    };
    assert!(matches!(one.why, Why::Key(_)), "{}", one.why);
    let at = one.place.start..one.place.start + one.place.len;
    assert!(text[at] == *value, "another part was found");
}

#[test]
fn a_key_is_found_by_its_form() {
    let keys = [
        token(),
        ["AK", "IA", &made(2, UPPER, 16)].concat(),
        ["glp", "at-", &made(3, ALNUM, 20)].concat(),
        [
            "xo",
            "xb-",
            &made(4, b"0123456789", 12),
            "-",
            &made(5, ALNUM, 24),
        ]
        .concat(),
        ["AI", "za", &made(6, ALNUM, 35)].concat(),
        ["sk", "_live_", &made(7, ALNUM, 24)].concat(),
        ["sk", "-test", &made(8, ALNUM, 24)].concat(),
        ["sk", "-proj-", &made(9, ALNUM, 48)].concat(),
        ["np", "m_", &made(10, ALNUM, 36)].concat(),
        ["S", "K", &made(11, HEX, 32)].concat(),
        [
            "ey",
            "J",
            &made(12, ALNUM, 20),
            ".ey",
            "J",
            &made(13, ALNUM, 40),
            ".",
            &made(14, ALNUM, 43),
        ]
        .concat(),
        ["123456789", ":A", "A", &made(15, ALNUM, 33)].concat(),
    ];
    for key in &keys {
        is_key(&format!("a = \"{key}\"\n"), key);
        is_key(key, key);
        is_key(&format!("{{\"a\":\"first\\n{key}\\nlast\"}}"), key);
    }
}

#[test]
fn part_of_a_longer_word_is_no_key() {
    let id = ["AK", "IA", &made(2, UPPER, 16)].concat();
    assert_eq!(why(&format!("X{id}")), []);
    assert_eq!(why(&format!("{id}7")), []);
    assert_eq!(why("a task-list-with-many-words-1-and-2"), []);
    assert_eq!(why(&["AK", "IA", "IOSFODNN7EXAMPLE"].concat()), []);
}

#[test]
fn a_private_key_is_found_whole() {
    let dashes = "-".repeat(5);
    let block = |kind: &str, line: &str| {
        let body = format!("{}\n{}", made(20, ALNUM, 64), made(21, ALNUM, 40));
        format!(
            "{dashes}BEGIN {kind}{dashes}{line}{}{line}{dashes}END {kind}{dashes}",
            body.replace('\n', line)
        )
    };
    for line in ["\n", "\r\n", "\\n"] {
        for kind in [
            "PRIVATE KEY",
            "RSA PRIVATE KEY",
            "OPENSSH PRIVATE KEY",
            "PGP PRIVATE KEY BLOCK",
        ] {
            let key = block(kind, line);
            is_key(&format!("x\n{key}\ny"), &key);
        }
        assert_eq!(why(&block("PUBLIC KEY", line)), []);
        assert_eq!(why(&block("CERTIFICATE", line)), []);
    }
    // Without its end it is one too.
    let key = block("PRIVATE KEY", "\n");
    assert_eq!(why(&key[..90]).len(), 1);
    // The first line alone is only being talked about.
    assert_eq!(
        why(&format!(
            "starts with {dashes}BEGIN PRIVATE KEY{dashes} and then the key"
        )),
        []
    );
}

#[test]
fn a_long_value_that_looks_random_is_found() {
    let value = made(30, ALNUM, 40);
    assert_eq!(why(&format!("x {value} y")), [Why::Random]);
    assert_eq!(why(&format!("--{value}")), [Why::Random]);
    // Without a name this may be a hash. With one it is a secret.
    let hex = made(31, HEX, 64);
    assert_eq!(why(&hex), []);
    assert_eq!(why(&format!("client_secret: '{hex}'")), [Why::Named]);
    assert_eq!(why(&format!("\"API_KEY\": \"{hex}\"")), [Why::Named]);
    assert_eq!(why(&format!("Authorization: Bearer {hex}")), [Why::Named]);
    assert_eq!(why(&format!("tokenHash = {hex}")), []);
}

#[test]
fn what_everybody_may_read_is_not_found() {
    let value = made(32, ALNUM, 43);
    let block = format!(
        "{}\n{}\n{}\n",
        made(33, ALNUM, 76),
        made(34, ALNUM, 76),
        made(35, ALNUM, 20)
    );
    let open = [
        format!("\"integrity\": \"sha512-{}==\"", made(36, ALNUM, 86)),
        format!("golang.org/x/net v0.1.0 h1:{value}="),
        format!("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5{value}"),
        format!("url(data:font/woff2;base64,{})", made(37, ALNUM, 90)),
        block,
        "crates/avcs-repo/src/UserProfile2Button/index".into(),
        "aVeryLongNameOfAFunctionThatSomebodyWrote2Times".into(),
        "Win32_System_Com_StructuredStorage".into(),
        "secret(X509CertificateTemplatePrivateKeyFlag2)".into(),
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/".into(),
        "token: process.env.GITHUB_TOKEN_FOR_RELEASE_2".into(),
    ];
    for text in &open {
        assert_eq!(why(text), [], "{text}");
    }
}

#[test]
fn a_password_in_a_url_is_found() {
    assert_eq!(why("postgres://app:hunter22x@db/main"), [Why::Password]);
    for text in [
        "postgres://user:password@db",
        "https://a:${PW}@b",
        "http://localhost:8080/@x",
        "a://u:***@b",
    ] {
        assert_eq!(why(text), [], "{text}");
    }
}

#[test]
fn phone_numbers_are_found() {
    let numbers = [
        "010-2345-6789",
        "01023456789",
        "010 2345 6789",
        "+82-10-2345-6789",
        "+821023456789",
        "821023456789",
        "02-345-6789",
        "031-234-5670",
        "+1 415-234-5670",
        "(415) 234-5670",
        "415-234-5670",
        "+44 20 7946 0958",
    ];
    for number in numbers {
        assert_eq!(why(number), [Why::Phone], "{number}");
        assert_eq!(why(&format!("tel={number}, x")), [Why::Phone], "{number}");
    }
    let others = [
        "1766991600000",
        "2026-12-29",
        "192.168.100.200",
        "1.2.3456",
        "010-1234-5678",
        "010-0000-0000",
        "415-555-0123",
        "v010-2345-6789",
        "0102345678901",
        "010-2345-6789-1",
        "200 300 4000",
        "3.141592653589",
        "+000000-01-01",
    ];
    for text in others {
        assert_eq!(why(text), [], "{text}");
    }
}

#[test]
fn mail_addresses_are_found() {
    let name = ["jane.doe", "+x", "@"].concat();
    for host in ["corp.io", "mail.corp.co.kr"] {
        assert_eq!(why(&format!("by <{name}{host}>.")), [Why::Mail]);
    }
    let others = [
        "example.com",
        "a.example.org",
        "host.test",
        "x",
        "2x.png",
        "1.2.3",
        "users.noreply.github.com",
    ];
    for host in others {
        assert_eq!(why(&format!("{name}{host}")), [], "{host}");
    }
    assert_eq!(why(&["git", "@", "github.com:izagood/avcs"].concat()), []);
}

#[test]
fn the_place_is_told() {
    let text = format!("one\ntwo {}\nthree {}\n", token(), "010-2345-6789");
    let found = in_bytes(text.as_bytes());
    let told: Vec<String> = found.iter().map(ToString::to_string).collect();
    assert_eq!(
        told,
        [
            "line 2: looks like a key: GitHub token",
            "line 3: a phone number"
        ]
    );
    assert_eq!((found[0].place.start, found[0].place.len), (8, 40));
}

#[test]
fn utf_16_is_read() {
    let text = format!("한글\n{}", token());
    for (mark, of) in [
        ([0xff, 0xfe], u16::to_le_bytes as fn(u16) -> [u8; 2]),
        ([0xfe, 0xff], u16::to_be_bytes),
    ] {
        let units = text.encode_utf16().flat_map(of);
        let bytes: Vec<u8> = mark.into_iter().chain(units).collect();
        let found = in_bytes(&bytes);
        assert_eq!(found.len(), 1);
        let place = &found[0].place;
        assert_eq!((place.line, place.start, place.len), (2, 8, 80));
    }
}

fn record(json: &str) -> Vec<Found> {
    in_record(&Value::from_json(json).unwrap())
}

fn fields(found: &[Found]) -> Vec<(&str, bool)> {
    found
        .iter()
        .map(|one| (one.place.field.as_deref().unwrap(), one.place.is_name))
        .collect()
}

#[test]
fn a_record_is_looked_at_whole() {
    let key = token();
    let known = record(&format!(r#"{{"type":"intent","title":"use {key}"}}"#));
    assert_eq!(fields(&known), [("title", false)]);
    let value = record(&format!(
        r#"{{"type":"operation","body":{{"x":[1,{{"y":"{key}"}}]}}}}"#
    ));
    assert_eq!(fields(&value), [("body.x[1].y", false)]);
    let name = record(&format!(
        r#"{{"type":"operation","body":{{"a {key}":{{"b":"010-2345-6789"}}}}}}"#
    ));
    let hidden = format!("body.a {HIDDEN}");
    let below = format!("{hidden}.b");
    assert_eq!(fields(&name), [(&hidden[..], true), (&below[..], false)]);
    assert_eq!(fields(&record(r#"{"x":821023456789}"#)), [("x", false)]);
}

#[test]
fn the_file_in_a_record_is_looked_at() {
    let data = avcs_core::base64::encode(format!("a\nb {}", token()).as_bytes());
    let found = record(&format!(
        r#"{{"type":"blob","encoding":"base64","data":"{data}"}}"#
    ));
    assert_eq!(fields(&found), [("data", false)]);
    assert_eq!((found[0].place.line, found[0].place.start), (2, 4));
}

#[test]
fn the_signatures_and_hashes_of_a_record_are_not_found() {
    let sig = avcs_core::base64::encode(&(0..64).map(|n| (n * 37 + 11) as u8).collect::<Vec<_>>());
    let hash = made(40, HEX, 32);
    let json = format!(
        r#"{{"type":"operation","sig":{{"keyId":"agent:7f3a91c2","sig":"{sig}"}},"salt":"{hash}","blobOid":"blob:{hash}"}}"#
    );
    assert_eq!(record(&json), []);
    // The same text in another field, and another text in this one, are.
    assert_eq!(
        fields(&record(&format!(r#"{{"x":"{sig}"}}"#))),
        [("x", false)]
    );
    let other = made(41, ALNUM, 40);
    assert_eq!(
        fields(&record(&format!(r#"{{"sig":"{other}"}}"#))),
        [("sig", false)]
    );
    assert_eq!(
        fields(&record(&format!(r#"{{"sig":"{}"}}"#, token()))),
        [("sig", false)]
    );
}

#[test]
fn a_deep_record_takes_no_stack() {
    let mut value = Value::Str(token());
    for _ in 0..2_000 {
        value = Value::Arr(vec![value]);
    }
    assert_eq!(in_record(&value).len(), 1);
}

#[test]
fn a_pass_is_for_one_value_in_one_file() {
    let (one, other) = (token(), ["gh", "p_", &made(50, ALNUM, 36)].concat());
    let found = in_bytes(format!("{one}\n{other}\n{one}").as_bytes());
    assert_eq!(Pass::new("a.txt", &found[0], " \n"), Err(NoReason));
    let pass = Pass::new("a.txt", &found[0], "only in a test").unwrap();
    assert_eq!((pass.file(), pass.reason()), ("a.txt", "only in a test"));
    let left = not_passed("a.txt", found.clone(), std::slice::from_ref(&pass));
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].place.line, 2);
    assert_eq!(not_passed("b.txt", found, &[pass]).len(), 3);
}

#[test]
fn no_value_is_shown() {
    let key = token();
    let text = format!("dir/{key}/010-2345-6789.txt");
    assert_eq!(hide(&text), format!("dir/{HIDDEN}/{HIDDEN}.txt"));
    let mut found = in_bytes(text.as_bytes());
    found.extend(record(&format!(r#"{{"{key}":"{key}"}}"#)));
    let pass = Pass::new("a", &found[0], "a test").unwrap();
    let shown = format!("{found:?} {pass:?} {} {}", found[0], found[2]);
    assert!(!shown.contains(&key[4..]) && !shown.contains("2345"));
    // Nor what it could be guessed from.
    let mark = avcs_core::sha256(key.as_bytes());
    assert!(
        !shown.contains(&format!("{mark:?}"))
            && !shown.contains(&avcs_core::sha256_hex(key.as_bytes()))
    );
}

#[test]
fn a_hostile_text_takes_no_longer_than_its_length() {
    let dashes = "-".repeat(5);
    let texts = [
        format!("{dashes}BEGIN PRIVATE KEY{dashes}"),
        "://a:".into(),
        "a@".into(),
        "eyJ".into(),
        "+1-".into(),
        "(".into(),
        "@a.".into(),
        "sk-".into(),
        "1".into(),
        "a".into(),
        "\n".into(),
        "-".into(),
        "0-".into(),
    ];
    for part in texts {
        let text = part.repeat((1 << 18) / part.len());
        let start = std::time::Instant::now();
        in_bytes(text.as_bytes());
        assert!(start.elapsed().as_secs() < 20, "{part}");
    }
}
