//! Measures the finder: `measure miss` tells how many made-up values it misses, and
//! `measure scan <dir>...` how much it finds in the files there and how long that takes. No value
//! is shown, only its place.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use avcs_core::Value;
use avcs_secrets::{Why, in_bytes, in_record};

const EACH: usize = 20_000;

fn main() {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("miss") => miss(),
        Some("scan") => scan(args.map(PathBuf::from).collect()),
        _ => eprintln!("usage: measure miss | measure scan <dir>..."),
    }
}

struct Made(u64);

impl Made {
    fn text(&mut self, alphabet: &[u8], len: usize) -> String {
        let next = |_| {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            char::from(alphabet[(self.0 >> 33) as usize % alphabet.len()])
        };
        (0..len).map(next).collect()
    }
}

fn miss() {
    const DIGITS: &[u8] = b"0123456789";
    const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    const ALNUM: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const BASE64: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/";
    const SIGNS: &[u8] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#%^&*_-+";
    let all_signs: Vec<u8> = (b'!'..=b'~').filter(|b| !b"\"'`\\".contains(b)).collect();
    let mut made = Made(0x5eed_5eed_5eed_5eed);
    let mut tell = |what: &str, make: &mut dyn FnMut(&mut Made) -> String| {
        let missed = (0..EACH).filter(|_| in_bytes(make(&mut made).as_bytes()).is_empty());
        let missed = missed.count();
        println!("{:6.2}%  {what}", 100.0 * missed as f64 / EACH as f64);
    };
    for len in [20, 24, 32, 40, 64] {
        tell(&format!("{len} of base62, no name"), &mut |m| {
            m.text(ALNUM, len)
        });
        tell(&format!("{len} of base64, no name"), &mut |m| {
            m.text(BASE64, len)
        });
        tell(&format!("{len} of a-z0-9, no name"), &mut |m| {
            m.text(LOWER, len)
        });
    }
    for len in [8, 10, 12, 15, 16, 20, 32] {
        tell(&format!("{len} of base62, named"), &mut |m| {
            format!("api_key = \"{}\"", m.text(ALNUM, len))
        });
        tell(&format!("{len} of a-z0-9, named"), &mut |m| {
            format!("api_key = \"{}\"", m.text(LOWER, len))
        });
    }
    for len in [32, 64] {
        tell(&format!("{len} of hex, no name"), &mut |m| {
            m.text(b"0123456789abcdef", len)
        });
        tell(&format!("{len} of hex, named"), &mut |m| {
            format!("api_key = \"{}\"", m.text(b"0123456789abcdef", len))
        });
    }
    for len in [8, 12, 15, 18, 24, 32, 64] {
        tell(&format!("{len} of base62 and signs, named"), &mut |m| {
            format!("password = \"{}\"", m.text(SIGNS, len))
        });
        tell(&format!("{len} of all signs but quotes, named"), &mut |m| {
            format!("password = \"{}\"", m.text(&all_signs, len))
        });
        tell(
            &format!("{len} of base62, named in a line of its own"),
            &mut |m| format!("API_KEY={}\n", m.text(ALNUM, len)),
        );
    }
    // All signs, in the places where the end of a value is known.
    let every: Vec<u8> = (b'!'..=b'~').collect();
    let bare: Vec<u8> = (b'!'..=b'~').filter(|b| !b"\"'`".contains(b)).collect();
    for len in [12, 18] {
        tell(&format!("{len} of all signs, in a line"), &mut |m| {
            format!("PASSWORD={}\n", m.text(&bare, len))
        });
        tell(&format!("{len} of all signs, a line in quotes"), &mut |m| {
            format!("- \"PASSWORD={}\"\n", m.text(&all_signs, len))
        });
    }
    for len in [12, 18] {
        for (before, after) in [("", ""), ("", "\n"), ("Bearer ", "")] {
            let what = format!("{len} of all signs, in a field, {before:?} {after:?}");
            let missed = (0..EACH).filter(|_| {
                let text = format!("{before}{}{after}", made.text(&every, len));
                let field = [("password".to_owned(), Value::Str(text))];
                in_record(&Value::Obj(field.into_iter().collect())).is_empty()
            });
            let missed = missed.count();
            println!("{:6.2}%  {what}", 100.0 * missed as f64 / EACH as f64);
        }
    }
    let mut tell = |what: &str, make: &mut dyn FnMut(&mut Made) -> String| {
        let missed = (0..EACH).filter(|_| in_bytes(make(&mut made).as_bytes()).is_empty());
        let missed = missed.count();
        println!("{:6.2}%  {what}", 100.0 * missed as f64 / EACH as f64);
    };
    tell("a key with a form (GitHub)", &mut |m| {
        format!("gh{}{}", "p_", m.text(ALNUM, 36))
    });
    tell("a key with a form (sk-, 20)", &mut |m| {
        format!("s{}{}", "k-", m.text(ALNUM, 20))
    });
    tell("a key with a form (sk-, 48)", &mut |m| {
        format!("s{}{}", "k-", m.text(ALNUM, 48))
    });
    tell("a password of 12 in a URL", &mut |m| {
        format!("redis://app:{}@db", m.text(ALNUM, 12))
    });
    tell("a phone number, with dashes", &mut |m| {
        format!("010-{}-{}", m.text(DIGITS, 4), m.text(DIGITS, 4))
    });
    tell("a phone number, without", &mut |m| {
        format!("010{}", m.text(DIGITS, 8))
    });
    tell("a mail address", &mut |m| {
        format!("{}@{}.com", m.text(LOWER, 8), m.text(LOWER, 6))
    });
}

fn scan(mut left: Vec<PathBuf>) {
    let (mut files, mut bytes, mut took) = (0, 0, Duration::ZERO);
    let mut counts: BTreeMap<Option<Why>, (usize, usize)> = BTreeMap::new();
    let mut slowest = (Duration::ZERO, PathBuf::new());
    while let Some(path) = left.pop() {
        let Ok(kind) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if kind.is_dir() {
            let inner = std::fs::read_dir(&path).into_iter().flatten().flatten();
            left.extend(inner.map(|e| e.path()).filter(|p| !p.ends_with(".git")));
            continue;
        }
        let Some(read) = kind.is_file().then(|| std::fs::read(&path).ok()).flatten() else {
            continue;
        };
        let start = Instant::now();
        let found = in_bytes(&read);
        let time = start.elapsed();
        took += time;
        if time > slowest.0 {
            slowest = (time, path.clone());
        }
        files += 1;
        bytes += read.len();
        let mut seen = Vec::new();
        let count = counts.entry(None).or_default();
        count.0 += found.more;
        count.1 += usize::from(found.more > 0);
        for one in found.told {
            println!("{}: {one}", path.display());
            let count = counts.entry(Some(one.why)).or_default();
            count.0 += 1;
            if !seen.contains(&one.why) {
                seen.push(one.why);
                count.1 += 1;
            }
        }
    }
    eprintln!(
        "{files} files, {bytes} bytes, {took:?}; the slowest took {:?}: {}",
        slowest.0,
        slowest.1.display()
    );
    for (why, (all, of)) in counts {
        let why = why.map_or("more, not told".into(), |why| why.to_string());
        eprintln!("{all:6} in {of:5} files: {why}");
    }
}
