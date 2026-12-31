//! What is in a file, and the blob for it.

use std::collections::HashMap;
use std::rc::Rc;

use avcs_core::{Value, base64, compute_oid, sha256_hex};
use avcs_objects::record::MOST_PARTS;
use avcs_objects::tree::LONGEST_TARGET;

use crate::{File, Folders, LandError};

/// The contents that were read and are what their hashes say, by the numbers in the oid and the
/// digest, with the oids of the parts if there are any.
pub(crate) type Known = HashMap<[u128; 3], Option<Rc<[String]>>>;

fn key_of(file: &File) -> Option<[u128; 3]> {
    let number = |hex: Option<&str>| u128::from_str_radix(hex?, 16).ok();
    Some([
        number(file.oid.strip_prefix("blob_"))?,
        number(file.digest.get(..32))?,
        number(file.digest.get(32..))?,
    ])
}

/// How many bytes a file has at most. A blob can have one part many times, so that few records make
/// a content that does not fit in memory.
pub const MOST_CONTENT: usize = 1024 * 1024 * 1024;
/// Up to how many bytes a content is in one blob.
const ONE_BLOB: usize = 256 * 1024;
/// How many bytes each part of a larger one has.
const PART: usize = 64 * 1024;

/// The records of one content.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltBlob {
    /// The blob with the content or with the list of its parts.
    pub oid: String,
    /// The SHA-256 of the content.
    pub digest: String,
    /// The records to store, with their oids.
    pub records: Vec<(String, Value)>,
}

fn record(fields: Vec<(&str, Value)>) -> Result<(String, Value), LandError> {
    let map = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
    Ok((compute_oid("blob", &map)?, Value::Obj(map)))
}

fn text(s: impl Into<String>) -> Value {
    Value::Str(s.into())
}

/// The blob for `content`, and its parts if it is large. The same content always gets the same one.
pub fn build_blob(content: &[u8]) -> Result<BuiltBlob, LandError> {
    let whole = |data: &[u8]| {
        record(vec![
            ("data", text(base64::encode(data))),
            ("encoding", text("base64")),
            ("type", text("blob")),
        ])
    };
    let mut records = Vec::new();
    if content.len() <= ONE_BLOB {
        records.push(whole(content)?);
    } else {
        for part in content.chunks(PART) {
            records.push(whole(part)?);
        }
        let parts = records.iter().map(|(oid, _)| text(oid)).collect();
        records.push(record(vec![
            ("chunked", Value::Bool(true)),
            ("chunks", Value::Arr(parts)),
            ("data", text("")),
            ("encoding", text("base64")),
            ("type", text("blob")),
        ])?);
    }
    Ok(BuiltBlob {
        oid: records[records.len() - 1].0.clone(),
        digest: sha256_hex(content),
        records,
    })
}

/// The oids of the parts of `blob`. None of them is read if there are too many.
fn parts_of(oid: &str, blob: &Value) -> Result<Vec<String>, LandError> {
    let damaged = || LandError::Damaged(oid.to_owned());
    match blob.get("chunks") {
        None => Ok(Vec::new()),
        Some(Value::Arr(parts)) if parts.len() > MOST_PARTS => {
            Err(LandError::TooLarge(oid.to_owned()))
        }
        Some(Value::Arr(parts)) => parts
            .iter()
            .map(|part| part.as_str().map(str::to_owned).ok_or_else(damaged))
            .collect(),
        Some(_) => Err(damaged()),
    }
}

impl Folders<'_> {
    /// The blob at `oid`, if what is there is that.
    fn blob(&self, oid: &str) -> Result<Value, LandError> {
        let blob = self.record(oid)?;
        let blob = blob.ok_or_else(|| LandError::Missing(oid.to_owned()))?;
        let is_it = match blob.as_obj() {
            // What has no canonical form has no oid either.
            Some(map) => compute_oid("blob", map).is_ok_and(|its| its == oid),
            None => false,
        };
        match is_it {
            true => Ok(blob),
            false => Err(LandError::Damaged(oid.to_owned())),
        }
    }

    /// The oids of the parts that `file` is stored in; none if it is in one blob.
    pub(crate) fn parts(&self, file: &File) -> Result<Rc<[String]>, LandError> {
        let key = key_of(file);
        if let Some(known) = key.and_then(|key| self.contents.borrow().get(&key).cloned()) {
            return Ok(known.unwrap_or_default());
        }
        Ok(parts_of(&file.oid, &self.blob(&file.oid)?)?.into())
    }

    /// Read what is in `file`, down to the last part, unless that was done before.
    pub(crate) fn look_at(&self, file: &File) -> Result<(), LandError> {
        let key = key_of(file);
        if key.is_some_and(|key| self.contents.borrow().contains_key(&key)) {
            return Ok(());
        }
        let blob = self.blob(&file.oid)?;
        if self.content_in(file, &blob, MOST_CONTENT)?.is_none() {
            return Err(LandError::TooLarge(file.oid.clone()));
        }
        let parts = parts_of(&file.oid, &blob)?;
        if let Some(key) = key {
            let parts = (!parts.is_empty()).then(|| parts.into());
            self.contents.borrow_mut().insert(key, parts);
        }
        Ok(())
    }

    /// What is in `file`, or where the link leads.
    pub fn content(&self, file: &File) -> Result<Vec<u8>, LandError> {
        let content = self.content_up_to(file, MOST_CONTENT)?;
        content.ok_or_else(|| LandError::TooLarge(file.oid.clone()))
    }

    /// Where `link` leads, if it is stored as a link is: in one blob, however short it is.
    pub(crate) fn link_target(&self, link: &File) -> Result<Option<Vec<u8>>, LandError> {
        let blob = self.blob(&link.oid)?;
        match blob.get("chunks") {
            Some(_) => Ok(None),
            None => self.content_in(link, &blob, LONGEST_TARGET),
        }
    }

    /// What is in `file`, unless it has more than `most` bytes. No more parts are read than it
    /// takes to tell.
    pub(crate) fn content_up_to(
        &self,
        file: &File,
        most: usize,
    ) -> Result<Option<Vec<u8>>, LandError> {
        self.content_in(file, &self.blob(&file.oid)?, most)
    }

    /// [`content_up_to`](Self::content_up_to) for a file whose blob was read.
    fn content_in(
        &self,
        file: &File,
        blob: &Value,
        most: usize,
    ) -> Result<Option<Vec<u8>>, LandError> {
        let data = |oid: &str, blob: &Value| {
            let data = blob.str_field("data").unwrap_or_default();
            match blob.str_field("encoding") {
                Some("utf8") => Ok(data.as_bytes().to_vec()),
                Some("base64") => {
                    base64::decode(data).ok_or_else(|| LandError::Damaged(oid.to_owned()))
                }
                _ => Err(LandError::Damaged(oid.to_owned())),
            }
        };
        let oids = parts_of(&file.oid, blob)?;
        let mut content = data(&file.oid, blob)?;
        let mut parts: HashMap<&String, Vec<u8>> = HashMap::new();
        let mut length = content.len();
        for oid in &oids {
            if length > most {
                break;
            }
            if !parts.contains_key(oid) {
                // A part has no parts: the digest would not fit.
                parts.insert(oid, data(oid, &self.blob(oid)?)?);
            }
            length += parts[oid].len();
        }
        if length > most {
            return Ok(None);
        }
        content.reserve_exact(length - content.len());
        for oid in &oids {
            content.extend(&parts[oid]);
        }
        match sha256_hex(&content) == file.digest {
            true => Ok(Some(content)),
            false => Err(LandError::Damaged(file.oid.clone())),
        }
    }
}
