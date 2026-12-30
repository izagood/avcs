//! What is found in files and records, and that no value is shown.
//!
//! Every key here is made up, and put together while the test runs.

use avcs_core::Value;
use avcs_secrets::{
    BadReason, Finds, Found, HIDDEN, MOST_TOLD, Part, Pass, Why, hide, in_bytes, in_record,
    left_in_bytes, left_in_record,
};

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

fn told(text: &str) -> Vec<Found> {
    let found = in_bytes(text.as_bytes());
    assert_eq!(found.more, 0);
    found.told
}

fn why(text: &str) -> Vec<Why> {
    told(text).iter().map(|one| one.why).collect()
}

#[track_caller]
fn is_key(text: &str, value: &str) {
    let found = told(text);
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
    let found = told(&text);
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
        let found = in_bytes(&bytes).told;
        assert_eq!(found.len(), 1);
        let place = &found[0].place;
        assert_eq!((place.line, place.start, place.len), (2, 8, 80));
    }
}

fn record(json: &str) -> Vec<Found> {
    in_record(&Value::from_json(json).unwrap()).told
}

fn fields(found: &[Found]) -> Vec<(&str, Part)> {
    found
        .iter()
        .map(|one| (one.place.field.as_deref().unwrap(), one.place.part))
        .collect()
}

#[test]
fn a_record_is_looked_at_whole() {
    let key = token();
    let known = record(&format!(r#"{{"type":"intent","title":"use {key}"}}"#));
    assert_eq!(fields(&known), [("title", Part::Value)]);
    let value = record(&format!(
        r#"{{"type":"operation","body":{{"x":[1,{{"y":"{key}"}}]}}}}"#
    ));
    assert_eq!(fields(&value), [("body.x[1].y", Part::Value)]);
    let name = record(&format!(
        r#"{{"type":"operation","body":{{"a {key}":{{"b":"010-2345-6789"}}}}}}"#
    ));
    let hidden = format!("body.a {HIDDEN}");
    let below = format!("{hidden}.b");
    assert_eq!(
        fields(&name),
        [(&hidden[..], Part::Name), (&below[..], Part::Value)]
    );
    assert_eq!(
        fields(&record(r#"{"x":821023456789}"#)),
        [("x", Part::Value)]
    );
}

#[test]
fn the_file_in_a_record_is_looked_at() {
    let data = avcs_core::base64::encode(format!("a\nb {}", token()).as_bytes());
    let found = record(&format!(
        r#"{{"type":"blob","encoding":"base64","data":"{data}"}}"#
    ));
    assert_eq!(fields(&found), [("data", Part::File)]);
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
        [("x", Part::Value)]
    );
    let other = made(41, ALNUM, 40);
    assert_eq!(
        fields(&record(&format!(r#"{{"sig":"{other}"}}"#))),
        [("sig", Part::Value)]
    );
    assert_eq!(
        fields(&record(&format!(r#"{{"sig":"{}"}}"#, token()))),
        [("sig", Part::Value)]
    );
}

#[test]
fn a_deep_record_takes_no_stack() {
    let mut value = Value::Str(token());
    for _ in 0..2_000 {
        value = Value::Arr(vec![value]);
    }
    assert_eq!(in_record(&value).told.len(), 1);
}

#[test]
fn a_pass_is_for_one_value_in_one_file() {
    let (one, other) = (token(), ["gh", "p_", &made(50, ALNUM, 36)].concat());
    let text = format!("{one}\n{other}\n{one}");
    let found = told(&text);
    let pass = Pass::new("a.txt", &found[0], "only in a test").unwrap();
    assert_eq!((pass.file(), pass.reason()), ("a.txt", "only in a test"));
    let passes = [pass];
    let left = left_in_bytes("a.txt", text.as_bytes(), &passes);
    assert_eq!((left.told.len(), left.more), (1, 0));
    assert_eq!(left.told[0].place.line, 2);
    assert_eq!(
        left_in_bytes("b.txt", text.as_bytes(), &passes).told.len(),
        3
    );
    let value = Value::from_json(&format!(r#"{{"a":"{one}","b":"{other}"}}"#)).unwrap();
    let left = left_in_record("a.txt", &value, &passes);
    assert_eq!(fields(&left.told), [("b", Part::Value)]);
    assert_eq!(left_in_record("b.txt", &value, &passes).told.len(), 2);
}

#[test]
fn a_reason_holds_no_value() {
    let hex = made(51, HEX, 32);
    let short = format!("{}7", made(52, ALNUM, 8));
    let text = format!("token = '{hex}'\npassword = '{short}'");
    let found = told(&text);
    assert_eq!(found.len(), 2);
    let new = |found: &Found, reason: &str| Pass::new("a", found, reason).map(|_| ());
    assert_eq!(new(&found[0], " \n"), Err(BadReason::Empty));
    // The value itself, which would not be found without its name.
    assert_eq!(why(&format!("{hex} is made up")), []);
    for (found, value) in [(&found[0], &hex), (&found[1], &short)] {
        let reason = format!("x{value} is made up");
        assert_eq!(new(found, &reason), Err(BadReason::HasSecret));
    }
    // Another one.
    let reason = format!("not like {}", token());
    assert_eq!(new(&found[0], &reason), Err(BadReason::HasSecret));
    assert_eq!(
        new(&found[0], "ask jane@corp.io"),
        Err(BadReason::HasSecret)
    );
    assert_eq!(new(&found[0], "made up"), Ok(()));
    // In UTF-16 as well.
    let units = text.encode_utf16().flat_map(u16::to_le_bytes);
    let bytes: Vec<u8> = [0xff, 0xfe].into_iter().chain(units).collect();
    let wide = in_bytes(&bytes).told;
    assert_eq!(new(&wide[1], &short), Err(BadReason::HasSecret));
}

#[test]
fn what_follows_an_open_block_is_looked_at() {
    let dashes = "-".repeat(5);
    let hex = made(60, HEX, 64);
    for kind in ["CERTIFICATE", "PUBLIC KEY"] {
        let first = format!("{dashes}BEGIN {kind}{dashes}");
        let last = format!("{dashes}END {kind}{dashes}");
        let body = format!("{}\n{}", made(61, ALNUM, 64), made(62, ALNUM, 40));
        for text in [
            format!("{first}\n{body}\n{last}\nAPI_KEY={hex}\n"),
            format!("{first}\n{body}\n{last}\nAPI_KEY=\"{hex}\"\n"),
        ] {
            assert_eq!(why(&text), [Why::Named]);
        }
        let value = made(63, ALNUM, 40);
        assert_eq!(
            why(&format!("{first}\n{body}\n{last}\n{value}")),
            [Why::Random]
        );
        // Without its end it is no block.
        assert_eq!(why(&format!("{first}\n{value}\n")), [Why::Random]);
        assert_eq!(
            why(&format!("{first}\n{value}\n{dashes}END OTHER{dashes}\n")),
            [Why::Random]
        );
    }
}

#[test]
fn only_several_long_lines_are_a_file_in_a_text() {
    let (long, other) = (made(64, ALNUM, 64), made(65, ALNUM, 64));
    assert_eq!(why(&format!("{long}\nword\n")), [Why::Random]);
    assert_eq!(why(&format!("word\n{long}\n")), [Why::Random]);
    let short = made(66, ALNUM, 40);
    for rule in ["-", "_", "/"] {
        let rule = rule.repeat(64);
        assert_eq!(why(&format!("{rule}\n{short}\n{rule}\n")), [Why::Random]);
        assert_eq!(why(&format!("{rule}\n{rule}\n{long}\n")), [Why::Random]);
    }
    assert_eq!(why(&format!("{long}\n{short}\n")).len(), 2);
    assert_eq!(why(&format!("{long}\n{other}\n{short}\n")), []);
}

#[test]
fn a_short_value_with_a_name_is_found() {
    let made = |len| format!("{}7", made(67, ALNUM, len - 1));
    for len in [8, 12, 15] {
        let value = made(len);
        for text in [
            format!("password = \"{value}\""),
            format!("{{\"api_key\":\"{value}\"}}"),
            format!("{{\\\"api_key\\\":\\\"{value}\\\"}}"),
            format!("token: '{value}'"),
            format!("A=1\nAPI_KEY={value}\nB=2"),
            format!("export API_KEY={value}\r\n"),
        ] {
            let found = told(&text);
            assert_eq!(found.len(), 1, "{len}");
            assert_eq!((found[0].why, found[0].place.len), (Why::Named, len));
        }
        for text in [
            format!("name = \"{value}\""),
            format!("password = {value}"),
            format!("f(1, token={value})"),
            format!("tokenHash = \"{value}\""),
            value,
        ] {
            assert_eq!(why(&text), []);
        }
    }
    let value = ["p@ss", "w0rd!"].concat();
    assert_eq!(why(&format!("password = '{value}'")), [Why::Named]);
    for value in ["7654321", "password", "123456789", "${PASS_1}", "example1"] {
        assert_eq!(why(&format!("password = '{value}'")), [], "{value}");
    }
    // From 16 on, one digit is enough.
    let value = ["qXvRtLpZ", "kWmB7nHs"].concat();
    assert_eq!(why(&format!("token = {value}")), [Why::Named]);
}

#[test]
fn a_value_with_signs_and_a_name_is_found_whole() {
    let signs = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789!@#%^&*,.:;?|~";
    // A sign and a digit are always in it, and one part of it is long by itself.
    let made = |len: usize| format!("7!{}", made(70, signs, len - 2));
    let parts = [&self::made(71, ALNUM, 24), "!", &self::made(72, ALNUM, 9)].concat();
    for value in [made(8), made(16), made(18), made(40), made(64), parts] {
        for (n, text) in [
            format!("password = \"{value}\""),
            format!("{{\\\"password\\\":\\\"{value}\\\"}}"),
            format!("A=1\nPASSWORD={value}\nB=2"),
        ]
        .iter()
        .enumerate()
        {
            let found = told(text);
            assert_eq!(found.len(), 1, "{n} of {}", value.len());
            assert_eq!(found[0].why, Why::Named);
            let at = found[0].place.start..found[0].place.start + found[0].place.len;
            assert!(text[at] == *value, "another part was found");
        }
        let found = record(&format!(r#"{{"body":{{"password":"{value}"}}}}"#));
        assert_eq!(fields(&found), [("body.password", Part::Value)]);
        assert_eq!(found[0].place.len, value.len());
    }
    let value = made(18);
    for text in [
        format!("title = \"{value}\""),
        format!("password = \"{}\"", made(65)),
        format!("password = \"{}!\"", "x".repeat(17)),
        "token_url: \"https://login.host.io/v2/token\"".into(),
        format!("token = \"sha256:{}\"", self::made(73, HEX, 40)),
        "password = \"your-password.123\"".into(),
        "token_kind = \"userProfileSettings2\"".into(),
    ] {
        assert_eq!(why(&text), [], "{text}");
    }
    let url = r#"{"token_url":"https://login.host.io/v2/token"}"#;
    assert_eq!(record(url), []);
    // A key in such a value is still told as a key, and so is what else is in it.
    let text = format!("token = \"v1.{}\"", token());
    assert!(matches!(why(&text)[..], [Why::Key(_)]));
    let id = ["AK", "IA", &self::made(2, UPPER, 16)].concat();
    let text = format!("token = \"{id}.{}\"", self::made(71, ALNUM, 24));
    assert!(matches!(why(&text)[..], [Why::Key(_), Why::Random]));
}

#[test]
fn a_value_in_quotes_may_have_any_sign() {
    let of = |signs: &str| ["7", &made(79, ALNUM, 8), signs, &made(80, ALNUM, 7)].concat();
    for signs in ["$", "(", "]", "}{", "<", "=", "&=)", "#$%"] {
        let value = of(signs);
        let found = told(&format!("password: '{value}'"));
        assert_eq!(found.len(), 1, "{signs}");
        assert_eq!(
            (found[0].why, found[0].place.len),
            (Why::Named, value.len())
        );
        let found = record(&format!(r#"{{"password":"{value}"}}"#));
        assert_eq!(fields(&found), [("password", Part::Value)], "{signs}");
    }
    // A program puts these together.
    for text in [
        "${A_1}.b.c",
        "$PASS_1.b",
        "a1.{name}",
        "get(1).x.y",
        "<the-1st.one>",
        "a.b[12]",
    ] {
        assert_eq!(why(&format!("password: '{text}'")), [], "{text}");
    }
}

#[test]
fn a_line_that_gives_a_value_has_many_forms() {
    let short = format!("{}7", made(74, ALNUM, 11));
    let signs = ["7!", &made(75, ALNUM, 7), "%", &made(76, ALNUM, 8)].concat();
    for value in [&short, &signs] {
        let line = format!("API_KEY={value}");
        for text in [
            format!("a:\n  {line}\n"),
            format!("\t{line}"),
            format!("a:\n  - {line}\n"),
            format!("- {line}"),
            format!("FROM x\nENV {line}\n"),
            format!("  export {line}\n"),
            format!("\u{feff}{line}\n"),
            format!("{line}  \nB=2"),
            format!("{line}\t\r\n"),
            format!("{line} # what it is for\n"),
        ] {
            let found = told(&text);
            assert_eq!(found.len(), 1, "{}", text.replace(value, HIDDEN));
            let place = &found[0].place;
            assert!(text[place.start..place.start + place.len] == *value);
        }
        for text in [
            format!("say {line}"),
            format!("a\u{feff}{line}"),
            format!("f(1,{line})"),
            format!("xENV {line}"),
            format!("-{line}"),
            format!("{line} and more"),
        ] {
            assert_eq!(why(&text), [], "{}", text.replace(value, HIDDEN));
        }
    }
}

#[test]
fn the_value_of_a_line_goes_to_its_end() {
    let of = |signs: &str| ["7", &made(81, ALNUM, 6), signs, &made(82, ALNUM, 6)].concat();
    for signs in [
        "=", "$", "(", ")]", "}{", "<", "&=)", "$=", "\"", "'", "`", "\\",
    ] {
        for value in [of(signs), format!("{signs}{}", of("!"))] {
            let is_quote = |c: char| "\"'`".contains(c);
            if value.starts_with(is_quote) {
                continue;
            }
            for text in [
                format!("A=1\nPASSWORD={value}\nB=2"),
                format!("  - DB_PASSWORD={value} # why\r\n"),
            ] {
                let found = told(&text);
                assert_eq!(found.len(), 1, "{signs}");
                assert_eq!(found[0].why, Why::Named);
                let at = found[0].place.start..found[0].place.start + found[0].place.len;
                assert!(text[at] == *value, "another part was found");
            }
        }
    }
    // Quotes around the value are not a part of it, and blanks are no quotes.
    let value = of("!");
    let found = told(&format!("PASSWORD=\"{value}\"\n"));
    assert_eq!((found.len(), found[0].place.start), (1, 10));
    assert_eq!(found[0].place.len, value.len());
    assert_eq!(why(&format!("password = {value} and more")), []);
    // What is in an open block is none.
    let dashes = "-".repeat(5);
    let [first, last] = ["BEGIN", "END"].map(|w| format!("{dashes}{w} PUBLIC KEY{dashes}"));
    let line = format!("PASSWORD=7{}", made(94, ALNUM, 11));
    assert_eq!(why(&format!("{first}\n{line}\n{last}\n")), []);
    assert_eq!(why(&format!("{first}\n{last}\n{line}\n")), [Why::Named]);
    for value in ["$(cat<a1.txt)", "${A_1:-b.c}", "get(1).x.y", "a1.b=<name>"] {
        assert_eq!(why(&format!("PASSWORD={value}\n")), [], "{value}");
    }
}

#[test]
fn a_line_may_have_quotes_around_its_name_and_value() {
    let short = format!("{}7", made(83, ALNUM, 11));
    let signs = ["7=", &made(84, ALNUM, 7), "$", &made(85, ALNUM, 8)].concat();
    for value in [&short, &signs] {
        for quote in ["\"", "'", "`", "\\\""] {
            let line = format!("{quote}DB_PASSWORD={value}{quote}");
            for text in [
                format!("a:\n  - {line}\n"),
                format!("[{line}, 1]"),
                line.clone(),
            ] {
                let found = told(&text);
                assert_eq!(found.len(), 1, "{quote}");
                let place = &found[0].place;
                assert!(text[place.start..place.start + place.len] == *value);
            }
        }
        for text in [
            format!("\"DB_PASSWORD={value}'"),
            format!("\"DB_PASSWORD={value} \""),
            format!("\"DB_HOST={value}\""),
            format!("\"say DB_PASSWORD={value}\""),
        ] {
            assert_eq!(why(&text), [], "{}", text.replace(value, HIDDEN));
        }
    }
}

#[test]
fn only_a_variable_or_a_hash_may_start_with_a_dollar() {
    let rest = made(86, ALNUM, 12);
    let is_found = |value: &str| {
        let texts = [
            format!("password: '{value}'"),
            format!("PASSWORD={value}\n"),
            format!("- \"PASSWORD={value}\""),
        ];
        let found = texts.map(|text| !why(&text).is_empty());
        let field = !record(&format!(r#"{{"password":"{value}"}}"#)).is_empty();
        assert_eq!(found, [field; 3], "{}", value.replace(&rest, HIDDEN));
        field
    };
    for value in [
        format!("$7{rest}"),
        format!("$a!{rest}"),
        format!("$!{rest}"),
        format!("$${rest}7"),
        format!("$A7@{rest}"),
    ] {
        assert!(is_found(&value), "{}", value.replace(&rest, HIDDEN));
    }
    for value in [
        "$DB_PASSWORD_1",
        "$PASS_1.b-c",
        "$PASS_1-old",
        "$PASS_1:$OTHER",
        "$HOME/pass.1",
        "${PASS_1:?no}",
        "$(pass_1)",
        "$2b$10$abc.def/1",
        "$$2y$$10$$abc.d",
        "$6$salt.1$abc",
        "$argon2id$v=19$m",
        "$$pbkdf2-sha256$$1",
    ] {
        assert!(!is_found(value), "{value}");
    }
}

#[test]
fn a_value_without_a_digit_is_found_by_its_signs() {
    const LETTERS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let of = |sign: &str| ["qX", &made(87, LETTERS, 5), sign, &made(88, LETTERS, 5)].concat();
    let texts = |value: &str| {
        [
            format!("password = \"{value}\""),
            format!("PASSWORD={value}\n"),
            format!("- 'PASSWORD={value}'"),
        ]
    };
    for sign in "!@#$%^&*".chars() {
        let value = of(&sign.to_string());
        for text in texts(&value) {
            assert_eq!(why(&text), [Why::Named], "{sign}");
        }
        let found = record(&format!(r#"{{"password":"{value}"}}"#));
        assert_eq!(fields(&found), [("password", Part::Value)], "{sign}");
    }
    for value in [
        of("."),
        of("-"),
        of(""),
        of("!").to_lowercase(),
        of("!").to_uppercase(),
        "qX!abcd".into(),
    ] {
        for text in texts(&value) {
            assert_eq!(why(&text), []);
        }
    }
}

#[test]
fn a_field_is_looked_at_without_what_is_around_its_value() {
    let field = |name: &str, text: &str| {
        let fields = [(name.to_owned(), Value::Str(text.to_owned()))];
        in_record(&Value::Obj(fields.into_iter().collect())).told
    };
    let of = |signs: &str| ["7", &made(89, ALNUM, 8), signs, &made(90, ALNUM, 7)].concat();
    let values = [
        format!("7{}", made(91, ALNUM, 11)),
        format!("7{}", made(92, ALNUM, 31)),
        made(93, HEX, 32),
        of("!"),
        of("\""),
        of("'`"),
        of("\\"),
        of("\\\"="),
    ];
    for value in &values {
        for (before, after) in [
            ("", ""),
            ("", "\n"),
            ("", "\r\n\r\n  \n"),
            (" \t\n", " "),
            ("Bearer ", ""),
            ("\n Basic  ", "\n"),
        ] {
            let text = format!("{before}{value}{after}");
            let found = field("password", &text);
            assert_eq!(found.len(), 1, "{before:?} {after:?}");
            assert!(matches!(found[0].why, Why::Named | Why::Random));
            let at = found[0].place.start..found[0].place.start + found[0].place.len;
            assert!(text[at] == *value, "another part was found");
            // A long one is found whatever its name is.
            if value.len() < 20 {
                assert_eq!(field("title", &text), []);
            }
        }
        // It is not the name of all that the value talks about.
        if value.len() < 20 {
            assert_eq!(field("password", &format!("it was {value}")), []);
            assert_eq!(field("password", &format!("{value} it was")), []);
        }
    }
    // What is before the value is looked at as well.
    let id = ["AK", "IA", &made(2, UPPER, 16)].concat();
    let found = field("password", &format!("{id} {}", values[0]));
    assert!(matches!(found[0].why, Why::Key(_)));
    assert_eq!((found.len(), found[1].why), (2, Why::Named));
}

#[test]
fn what_a_browser_wrote_for_an_approval_is_not_found() {
    let digest: Vec<u8> = (0..32).map(|n| (n * 37 + 11) as u8).collect();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let challenge = avcs_core::base64::encode(&digest);
    let challenge = challenge.replace('+', "-").replace('/', "_");
    let challenge = challenge.trim_end_matches('=');
    let client = |kind: &str, challenge: &str, rest: &str| {
        let json = format!(
            r#"{{"type":"{kind}","challenge":"{challenge}","origin":"https://a.io"{rest}}}"#
        );
        avcs_core::base64::encode(json.as_bytes())
    };
    let approval = |kind: &str, name: &str, data: &str| {
        record(&format!(
            r#"{{"type":"{kind}","requestDigest":"{hex}","{name}":"{data}"}}"#
        ))
    };
    let good = client("webauthn.get", challenge, r#","crossOrigin":false"#);
    let place = "clientDataJSON";
    assert_eq!(approval("owner_approval", place, &good), []);
    // In another place, or with something else in it, it is as any other text.
    let secret = made(77, ALNUM, 24);
    let other = avcs_core::base64::encode(&digest.iter().rev().copied().collect::<Vec<_>>());
    let other = other.replace('+', "-").replace('/', "_");
    let wrong = [
        approval("intent", place, &good),
        approval("owner_approval", "other", &good),
        approval("owner_approval", place, &secret),
        approval(
            "owner_approval",
            place,
            &client("webauthn.create", challenge, ""),
        ),
        approval(
            "owner_approval",
            place,
            &client("webauthn.get", other.trim_end_matches('='), ""),
        ),
        approval(
            "owner_approval",
            place,
            &client("webauthn.get", challenge, &format!(r#","x":"{secret}""#)),
        ),
        record(&format!(
            r#"{{"type":"owner_approval","requestDigest":"{hex}","in":{{"{place}":"{good}"}}}}"#
        )),
    ];
    for (n, found) in wrong.iter().enumerate() {
        assert!(!found.is_empty(), "{n}");
    }
}

#[test]
fn the_name_of_a_field_is_the_name_of_its_value() {
    let hex = made(68, HEX, 64);
    let short = format!("{}7", made(69, ALNUM, 11));
    for value in [&hex, &short, &format!("Bearer {hex}")] {
        let found = record(&format!(r#"{{"body":{{"api_key":"{value}"}}}}"#));
        assert_eq!(fields(&found), [("body.api_key", Part::Value)]);
        assert_eq!(found[0].why, Why::Named);
        let found = record(&format!(r#"{{"tokens":["{value}"]}}"#));
        assert_eq!(fields(&found), [("tokens[0]", Part::Value)]);
    }
    for name in ["title", "tokenHash"] {
        assert_eq!(record(&format!(r#"{{"{name}":"{hex}"}}"#)), []);
        assert_eq!(record(&format!(r#"{{"{name}":"{short}"}}"#)), []);
    }
    // It is the name of the whole value, and not of all that the value talks about.
    let text = format!(r#"{{"token":"was made by the change {hex}"}}"#);
    assert_eq!(record(&text), []);
}

#[test]
fn a_file_in_a_record_that_is_no_base64_is_looked_at_as_it_is() {
    let blob = |data: &str| {
        record(&format!(
            r#"{{"type":"blob","encoding":"base64","data":"{data}"}}"#
        ))
    };
    let found = blob(&format!("key {}", token()));
    assert_eq!(fields(&found), [("data", Part::Value)]);
    assert_eq!(found[0].place.start, 4);
    // This one can be read as base64 too.
    let id = ["AK", "IA", &made(2, UPPER, 16)].concat();
    assert_eq!(fields(&blob(&id)), [("data", Part::Value)]);
    let bytes: Vec<u8> = (0..60).map(|n| (n * 37 + 11) as u8).collect();
    assert_eq!(blob(&avcs_core::base64::encode(&bytes)), []);
}

#[test]
fn only_the_first_finds_are_told() {
    let text = "a@b.co\n".repeat(MOST_TOLD + 7);
    let found = in_bytes(text.as_bytes());
    assert_eq!((found.told.len(), found.more), (MOST_TOLD, 7));
    assert_eq!(found.told[MOST_TOLD - 1].place.line, MOST_TOLD);
    // What passes takes no room.
    let pass = Pass::new("a", &found.told[0], "made up").unwrap();
    let passes = [pass];
    assert!(left_in_bytes("a", text.as_bytes(), &passes).is_empty());
    let text = format!("{text}{}", token());
    let left = left_in_bytes("a", text.as_bytes(), &passes);
    assert_eq!((left.told.len(), left.more), (1, 0));
    assert_eq!(left.told[0].place.line, MOST_TOLD + 8);
}

#[test]
fn a_long_path_is_told_in_part() {
    let of = |finds: &Finds| -> usize {
        let fields = finds.told.iter().map(|one| one.place.field.as_ref());
        fields.map(|field| field.unwrap().len()).max().unwrap()
    };
    let items = vec![Value::Str("a@b.co".into()); MOST_TOLD + 7];
    let name = "한".repeat(50_000);
    let long = Value::Obj([(name, Value::Arr(items))].into_iter().collect());
    let found = in_record(&long);
    assert_eq!((found.told.len(), found.more), (MOST_TOLD, 7));
    assert!(of(&found) < 1100);
    let field = found.told[3].place.field.as_deref().unwrap();
    assert!(field.starts_with("한한") && field.ends_with("한[3]"));

    let mut deep = Value::Str("a@b.co".into());
    for _ in 0..2_000 {
        deep = Value::Obj([("in".to_owned(), deep)].into_iter().collect());
    }
    assert!(of(&in_record(&deep)) < 1100);
}

#[test]
fn no_value_is_shown() {
    let key = token();
    let text = format!("dir/{key}/010-2345-6789.txt");
    assert_eq!(hide(&text), format!("dir/{HIDDEN}/{HIDDEN}.txt"));
    let mut found = told(&text);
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
        "-sk-".into(),
        "-ghs_".into(),
        "-eyJaaaaaaaa.eyJaaaaaaaa".into(),
        "password='a1".into(),
        "password='a1!'".into(),
        "a!".into(),
        "a=".into(),
        "(1{".into(),
        format!("token='{}1!'", "a(".repeat(30)),
        "A_TOKEN=a1!a1!a1 ".into(),
        "\tA_TOKEN=a1!a1!a1\t#\n".into(),
        "\"A_TOKEN=a1!a1!a1".into(),
        "A_TOKEN=".into(),
        "\nA_TOKEN=$a".into(),
        "qX7vRt2LpZ4kWm9BnH ".into(),
        format!("token='{}1!'", "example.".repeat(7)),
        format!("token='{}1!' ", "a.".repeat(30)),
        format!("{dashes}BEGIN CERTIFICATE{dashes}\n"),
    ];
    for part in texts {
        let text = part.repeat((1 << 18) / part.len());
        let start = std::time::Instant::now();
        in_bytes(text.as_bytes());
        // In a field with the name of a secret as well, between many blanks.
        let blanks = " ".repeat(1 << 18);
        let text = Value::Str([&blanks[..], &text, &blanks].concat());
        in_record(&Value::Obj(
            [("token".to_owned(), text)].into_iter().collect(),
        ));
        assert!(start.elapsed().as_secs() < 20, "{part}");
    }
}

#[test]
fn no_run_of_letters_is_read_again_for_each_start_in_it() {
    let text = "-eyJ".repeat(1 << 22);
    let start = std::time::Instant::now();
    assert!(in_bytes(text.as_bytes()).is_empty());
    // Nor is the name of a field for each item in it.
    let items = Value::Arr(vec![Value::Str("x".into()); 100_000]);
    let value = Value::Obj([("n".repeat(1 << 20), items)].into_iter().collect());
    assert!(in_record(&value).is_empty());
    assert!(start.elapsed().as_secs() < 20);
}
