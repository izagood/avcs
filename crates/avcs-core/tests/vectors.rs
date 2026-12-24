//! `spec/canonical-vectors.json` against this implementation.

use avcs_core::identity::{public_key_from_private, sign_message, verify_message};
use avcs_core::{Value, assert_interop_safe, base64, canonicalize, compute_oid, sha256_hex};

fn vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../spec/canonical-vectors.json"
    );
    Value::from_json(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    match v.get(key) {
        Some(Value::Arr(a)) => a,
        other => panic!("{key}: expected an array, got {other:?}"),
    }
}

fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v.str_field(key).unwrap_or_else(|| panic!("missing {key}"))
}

fn unhex(h: &str) -> Vec<u8> {
    (0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn accepted_vectors_give_the_same_bytes_and_oid() {
    let v = vectors();
    let accepted = list(&v, "accepted");
    assert!(accepted.len() >= 10);
    for a in accepted {
        let (name, payload) = (s(a, "name"), a.get("payload").unwrap());
        assert_interop_safe(payload, "$").unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(canonicalize(payload).unwrap(), s(a, "canonical"), "{name}");
        let oid = compute_oid(s(a, "type"), payload.as_obj().unwrap()).unwrap();
        assert_eq!(oid, s(a, "oid"), "{name}");
    }
}

#[test]
fn rejected_vectors_are_refused() {
    let v = vectors();
    let rejected = list(&v, "rejected");
    assert!(rejected.len() >= 7);
    for r in rejected {
        assert!(
            assert_interop_safe(r.get("payload").unwrap(), "$").is_err(),
            "{} must be refused",
            s(r, "name")
        );
    }
}

#[test]
fn signature_vectors_match() {
    let v = vectors();
    let sigs = v.get("signatures").unwrap();
    let pair = sigs.get("key").unwrap();
    // The PEM is built here: the vector file deliberately carries no private-key PEM.
    let der = unhex(&format!(
        "{}{}",
        s(pair, "pkcs8DerPrefixHex"),
        s(pair, "seedHex")
    ));
    let label = "PRIVATE KEY";
    let pem = format!(
        "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
        base64::encode(&der)
    );
    let public = s(pair, "publicPem");
    assert_eq!(public_key_from_private(&pem).unwrap(), public);

    for m in list(sigs, "messages") {
        let (name, msg) = (s(m, "name"), s(m, "message"));
        let want = m
            .str_field("sig")
            .map_or_else(|| base64::encode(&unhex(s(m, "sigHex"))), str::to_owned);
        assert_eq!(sign_message(&pem, msg).unwrap(), want, "{name}");
        assert!(verify_message(public, msg, &want), "{name}");
        assert!(!verify_message(public, &format!("{msg}x"), &want), "{name}");
    }

    // The header itself is built by the hub client (a later stage); the bytes it signs and
    // the signatures over them are core's.
    for t in list(sigs, "transport") {
        let request = [
            s(t, "method"),
            s(t, "path"),
            s(t, "ts"),
            s(t, "nonce"),
            &sha256_hex(s(t, "body")),
        ]
        .join("\n");
        assert_eq!(request, s(t, "canonicalRequest"));
        for (field, material) in [
            ("sig", s(t, "canonicalRequest")),
            ("bsig", s(t, "canonicalRequestScoped")),
        ] {
            let sig = sign_message(&pem, material).unwrap();
            assert!(
                s(t, "header").contains(&format!(" {field}=\"{sig}\"")),
                "{field}"
            );
        }
    }
}
