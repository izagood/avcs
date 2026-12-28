//! The records of the keys of a server, of a repository that moves to another one, and of what is
//! hidden and erased.

use super::*;

/// An oid with its whole hash.
pub(super) const COMMIT: Shape = Obj(&[
    Field("oid", Oid(&["commit"]), REQUIRED),
    Field("digest", Digest, REQUIRED),
]);
const DAY: i64 = 24 * 60 * 60;

pub(super) const KEY_FIELDS: &[Field] = &[
    Field(
        "step",
        One(&["first", "announce", "withdraw", "switch", "cut", "return"]),
        REQUIRED,
    ),
    Field("prev", OrNull(&Oid(&["server_key"])), REQUIRED),
    Field("publicKey", Key, OPTIONAL),
    Field("uses", Set(&One(&["commit", "test"]), &[]), OPTIONAL),
    Field("wait", Int(DAY), OPTIONAL),
    Field("throughCommit", COMMIT, OPTIONAL),
    Field("newKeySig", Sig64, OPTIONAL),
    Field(
        "legacyRootSig",
        Obj(&[Field("key", Key, REQUIRED), Field("sig", Sig64, REQUIRED)]),
        OPTIONAL,
    ),
    Field("moveOid", OrNull(&Oid(&["moved"])), OPTIONAL),
    Field("approvals", APPROVALS, OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
pub(super) const MOVED_FIELDS: &[Field] = &[
    Field("step", One(&["move", "release"]), REQUIRED),
    Field("lastCommit", COMMIT, REQUIRED),
    Field("switchOid", Oid(&["server_key"]), OPTIONAL),
    Field(
        "toServer",
        Obj(&[
            Field("serverId", Hex32, REQUIRED),
            Field("address", Address, REQUIRED),
        ]),
        OPTIONAL,
    ),
    Field("approvals", APPROVALS, OPTIONAL),
    Field("releases", Oid(&["moved"]), OPTIONAL),
    Field("returnOid", Oid(&["server_key"]), OPTIONAL),
    Field("carries", CARRIES, OPTIONAL),
    Field("resigns", Oid(&["moved"]), OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
const CARRIES: Shape = Set(
    &Oid(&["hide", "revoke", "grant", "change", "owner_keys"]),
    &[],
);

const HIDE: Shape = Oid(&["hide"]);
/// The kinds that can be hidden and erased. The parts of a large file are blobs, too.
const ERASABLE: &[&str] = &[
    "blob",
    "operation",
    "intent",
    "session",
    "verification",
    "proposal",
];

pub(super) const HIDE_FIELDS: &[Field] = &[
    Field("targets", Set(&AnyOid, &[]), REQUIRED),
    Field("why", One(&["secret", "personal"]), REQUIRED),
    Field(
        "step",
        One(&[
            "hide",
            "ask_erase",
            "cancel_erase",
            "ask_unhide",
            "cancel_unhide",
            "unhide",
        ]),
        REQUIRED,
    ),
    Field("prev", OrNull(&HIDE), REQUIRED),
    Field(
        "from",
        Obj(&[
            Field("repoId", Hex32, REQUIRED),
            Field("hideOid", HIDE, REQUIRED),
        ]),
        OPTIONAL,
    ),
    Field("via", One(&["key", "link"]), OPTIONAL),
    Field("masked", Oid(BLOB), OPTIONAL),
    Field("resigns", HIDE, OPTIONAL),
    Field("approvals", APPROVALS, OPTIONAL),
    Field("nonce", Hex32, REQUIRED),
];
pub(super) const ERASE_FIELDS: &[Field] = &[
    Field("hideOid", HIDE, REQUIRED),
    Field("askOid", HIDE, REQUIRED),
    Field(
        "targets",
        Set(
            &Obj(&[
                Field("oid", AnyOid, REQUIRED),
                Field("kind", One(ERASABLE), REQUIRED),
                Field("digest", OrNull(&Digest), REQUIRED),
            ]),
            &["oid"],
        ),
        REQUIRED,
    ),
    Field("firstSentAt", Time, REQUIRED),
    Field("erasedAt", Time, REQUIRED),
    Field("headCommit", Oid(&["commit"]), REQUIRED),
    Field("resigns", Oid(&["erase"]), OPTIONAL),
    Field(
        "remains",
        Set(&One(&["backup", "mirror", "clones", "forks"]), &[]),
        REQUIRED,
    ),
];

/// The fields that are there if `is_there` and only then. One that is null counts as there.
fn check_there(map: &Map, step: &str, is_there: bool, names: &[&str]) -> Checked {
    match names
        .iter()
        .find(|name| map.contains_key(**name) != is_there)
    {
        Some(name) if is_there => invalid(format!("{name} is missing in the step {step}")),
        Some(name) => invalid(format!("{name} is not for the step {step}")),
        None => Ok(()),
    }
}

pub(super) fn key_rules(map: &Map) -> Checked {
    let step = text(map, "step");
    let is = |steps: &[&str]| steps.contains(&step);
    for (steps, names) in [
        (
            &["first", "announce", "switch", "cut", "return"][..],
            &["publicKey", "uses"][..],
        ),
        (&["announce", "cut"], &["wait"]),
        (&["switch", "cut", "return"], &["throughCommit"]),
        (&["announce"], &["newKeySig"]),
        (&["cut", "return"], &["moveOid"]),
        (&["cut"], &["approvals"]),
    ] {
        check_there(map, step, is(steps), names)?;
    }
    if step != "first" {
        check_there(map, step, false, &["legacyRootSig"])?;
    }
    if is_null(map, "prev") != (step == "first") {
        return invalid("prev is null in the step first and only then");
    }
    if step == "return" && is_null(map, "moveOid") {
        return invalid("a return does not say which move it ends");
    }
    // The first key and the one after a cut sign their own records.
    let is_right = match (is_null(map, "serverKeyOid"), is_null(map, "by")) {
        (true, true) => is(&["first", "cut"]),
        (false, true) => !is(&["first", "cut"]),
        (true, false) => step == "withdraw",
        (false, false) => false,
    };
    match is_right {
        true => Ok(()),
        false => invalid(format!("the step {step} is signed by another key")),
    }
}

pub(super) fn moved_rules(map: &Map) -> Checked {
    let step = text(map, "step");
    let is_move = step == "move";
    check_there(map, step, is_move, &["switchOid", "toServer", "approvals"])?;
    check_there(map, step, !is_move, &["releases", "returnOid"])?;
    // An optional list is left out if it is empty.
    match is_move {
        true => check_there(map, step, false, &["carries"]),
        false => Ok(()),
    }
}

pub(super) fn hide_rules(map: &Map) -> Checked {
    let step = text(map, "step");
    if step != "hide" {
        check_there(map, step, false, &["from"])?;
        if is_null(map, "prev") {
            return invalid("the first step is to hide");
        }
    }
    if step != "unhide" {
        check_there(map, step, false, &["approvals"])?;
    }
    let is_cancel = matches!(step, "cancel_erase" | "cancel_unhide");
    check_there(map, step, is_cancel, &["via"])?;
    // Everything else is a computer's.
    let is_server = step == "unhide" || text(map, "via") == "link" || map.contains_key("from");
    match is_null(map, "by") == is_server {
        true => Ok(()),
        false => invalid(format!("this {step} is signed by the other kind of key")),
    }
}

/// How many milliseconds after the start of the year 0 `time`, which has the shape [`Time`], is.
fn millis(time: &str) -> i64 {
    let number = |at: std::ops::Range<usize>| {
        let digits = time.get(at).and_then(|digits| digits.parse::<i64>().ok());
        digits.unwrap_or_default()
    };
    // Years that start in March, so that a leap day is the last one.
    let (year, month) = match (number(0..4), number(5..7)) {
        (year, month @ 3..) => (year, month - 3),
        (year, month) => (year - 1, month + 9),
    };
    let leap = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    let days = year * 365 + leap + (month * 153 + 2) / 5 + number(8..10);
    let seconds = ((days * 24 + number(11..13)) * 60 + number(14..16)) * 60 + number(17..19);
    seconds * 1000 + number(20..23)
}

pub(super) fn erase_rules(map: &Map) -> Checked {
    for target in list(map, "targets").iter().filter_map(Value::as_obj) {
        let (oid, kind) = (text(target, "oid"), text(target, "kind"));
        if kind_of(oid) != Some(kind) {
            return invalid(format!("{oid} is not of the kind {kind}"));
        }
        if let Some(digest) = target.get("digest").and_then(Value::as_str)
            && (kind != "operation" || !is_ref_of(oid, digest))
        {
            return invalid(format!("{oid} has a hash, or another one"));
        }
    }
    let waited = millis(text(map, "erasedAt")) - millis(text(map, "firstSentAt"));
    match waited >= 7 * DAY * 1000 {
        true => Ok(()),
        false => invalid("it was erased less than 7 days after the first notice"),
    }
}

/// The oids in the `targets` of a `hide` that it hides. The others are passed over, and hiding
/// goes on with the rest. What the oids refer to does not matter, and need not be here.
pub fn hidden(hide: &Value) -> Vec<&str> {
    let targets = hide.as_obj().map_or(&[][..], |map| list(map, "targets"));
    let oids = targets.iter().filter_map(Value::as_str);
    oids.filter(|oid| kind_of(oid).is_some_and(|kind| ERASABLE.contains(&kind)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::millis;

    #[test]
    fn days_are_counted_over_months_and_leap_years() {
        for (from, to, days) in [
            ("2026-12-29", "2027-01-05", 7),
            ("2028-02-28", "2028-03-01", 2),
            ("2027-02-28", "2027-03-01", 1),
            ("2100-02-28", "2100-03-01", 1),
            ("2000-02-28", "2000-03-01", 2),
            ("1970-01-01", "2026-12-29", 20_816),
        ] {
            let at = |day: &str| millis(&format!("{day}T00:00:00.000Z"));
            assert_eq!(at(to) - at(from), days * 86_400_000, "{from} {to}");
        }
        let a = millis("2026-12-29T23:59:59.999Z");
        assert_eq!(millis("2026-12-30T00:00:00.000Z") - a, 1);
    }
}
