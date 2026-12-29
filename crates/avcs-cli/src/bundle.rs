//! A whole repository in one file.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use avcs_core::{Value, compute_oid};
use avcs_reducer::keys_of;
use avcs_repo::finish_redactions;
use avcs_store::ObjectStore;
use serde_json::{Value as Json, json};

use crate::Output;
use crate::args::Args;
use crate::commands::here;
use crate::error::CliError;
use crate::open::{open_to_write, tell_redactions};

/// `avcs bundle`
pub fn bundle(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let nothing = "nothing was bundled";
    let store = open_to_write(&dir, nothing, output)?;
    let out = args.word(1).filter(|w| !w.is_empty());
    let out = out.ok_or_else(|| CliError::told("usage: avcs bundle <out-file>"))?;
    // What an admin evicted must not leave with it.
    finish_redactions(&store)?;
    tell_redactions(&store, output)?;
    let private = private(&store)?;
    let mut objects = Vec::new();
    for object in store.list(None)? {
        let object = object?;
        if !object
            .str_field("oid")
            .is_some_and(|oid| private.contains(oid))
        {
            objects.push(Json::from(&object));
        }
    }
    let mut refs = store.list_refs()?;
    refs.retain(|_, oid| !private.contains(oid));
    let counts = (objects.len(), refs.len());
    let text = json!({ "version": 1, "objects": objects, "refs": refs }).to_string();
    let file = dir.join(out);
    fs::write(&file, text).map_err(CliError::at(&file))?;
    if !private.is_empty() {
        output.note(format!(
            "{} private object(s) are not in the bundle: private operations stay on this device",
            private.len()
        ));
    }
    output.say(format!(
        "bundled {} object(s) + {} ref(s) → {out}",
        counts.0, counts.1
    ));
    Ok(())
}

/// The private operations, and the contents that only they name.
fn private(store: &ObjectStore) -> Result<HashSet<String>, CliError> {
    let (mut private, mut hidden, mut public) = (HashSet::new(), HashSet::new(), HashSet::new());
    for op in store.list(Some("operation"))? {
        let op = op?;
        let is_private = op.get("private").and_then(Value::as_bool) == Some(true);
        let to = if is_private { &mut hidden } else { &mut public };
        let body = op.get("body");
        for field in ["blobOid", "baseBlobOid"] {
            to.extend(body.and_then(|body| Some(body.str_field(field)?.to_owned())));
        }
        if is_private {
            private.extend(op.str_field("oid").map(str::to_owned));
        }
    }
    if hidden.is_empty() {
        return Ok(private);
    }
    for all in [&mut hidden, &mut public] {
        for oid in all.clone() {
            if oid.starts_with("blob_")
                && store.has(&oid)?
                && let Some(Value::Arr(parts)) = store.get(&oid)?.get("chunks")
            {
                all.extend(parts.iter().filter_map(Value::as_str).map(str::to_owned));
            }
        }
    }
    private.extend(hidden.difference(&public).cloned());
    Ok(private)
}

/// `avcs unbundle`
pub fn unbundle(args: &Args, output: &mut Output) -> Result<(), CliError> {
    let dir = here()?;
    let store = open_to_write(&dir, "nothing was taken in", output)?;
    let file = args.word(1).filter(|w| !w.is_empty());
    let file = file.ok_or_else(|| CliError::told("usage: avcs unbundle <bundle-file>"))?;
    let (objects, refs) = read(&dir.join(file))?;
    let count = objects.len();
    // The mark of an eviction is not the content that its oid stands for.
    let (marks, objects): (Vec<Value>, Vec<Value>) = objects.into_iter().partition(is_mark);
    let puts = store.put_many(&objects)?;
    let mut index = Vec::new();
    for (object, put) in objects.iter().zip(&puts) {
        if let Some(reason) = &put.refused {
            output.note(format!("{} was not taken in: {reason}", put.oid));
            output.failed = true;
        } else if put.unreadable {
            output.note(format!("{} is damaged here and stays so", put.oid));
            output.failed = true;
        } else if object.str_field("type") == Some("operation")
            && let Ok(Ok(keys)) = object.to_typed().map(|op| keys_of(&op))
        {
            index.extend(keys.into_iter().map(|key| (key, put.oid.clone())));
        }
    }
    store.append_entity_index_many(&index)?;
    finish_redactions(&store)?;
    let mut set = 0;
    for (name, oid) in refs {
        if store.has(&oid)? {
            store.set_ref(&name, &oid)?;
            set += 1;
        }
    }
    tell_redactions(&store, output)?;
    if !marks.is_empty() {
        output.note(format!(
            "{} content(s) were evicted before the bundle was made, so they are not in it",
            marks.len()
        ));
    }
    output.say(format!("unbundled {count} object(s), {set} ref(s)"));
    Ok(())
}

fn is_mark(object: &Value) -> bool {
    object.get("redacted").and_then(Value::as_bool) == Some(true)
        && object.str_field("type") == Some("blob")
        && object.as_obj().is_some_and(|fields| {
            compute_oid("blob", fields).ok().as_deref() != object.str_field("oid")
        })
}

fn read(file: &Path) -> Result<(Vec<Value>, BTreeMap<String, String>), CliError> {
    let wrong = |why: String| CliError::told(format!("{}: {why}", file.display()));
    let text = fs::read(file).map_err(CliError::at(file))?;
    let text = String::from_utf8_lossy(&text);
    let whole: Json = serde_json::from_str(&text).map_err(|e| wrong(e.to_string()))?;
    let Some(objects) = whole.get("objects").and_then(Json::as_array) else {
        return Err(wrong("it has no objects, so it is not a bundle".into()));
    };
    // Each by itself, since how much may be in one is limited.
    let objects = objects.iter().map(|o| Value::from_json(&o.to_string()));
    let objects = objects.collect::<Result<Vec<_>, _>>();
    let objects = objects.map_err(|e| wrong(e.to_string()))?;
    let mut refs = BTreeMap::new();
    if let Some(Json::Object(all)) = whole.get("refs") {
        for (name, oid) in all {
            let oid = oid.as_str();
            let oid = oid.ok_or_else(|| wrong(format!("the ref {name:?} is no text")))?;
            refs.insert(name.clone(), oid.to_owned());
        }
    }
    Ok((objects, refs))
}
