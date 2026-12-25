//! Records that cannot be decoded, or redactions that are not in their place, but that a member
//! signed.

use std::cell::OnceCell;
use std::collections::BTreeSet;

use avcs_core::{Outline, Value, Wanted};
use avcs_objects::RoleName;

use crate::condition::signature_in;
use crate::fsio::read_opt;
use crate::membership::{Admins, author_field, role_weight};
use crate::oid::{has_type, is_oid, type_of};
use crate::pack::oid_written_in;
use crate::{ObjectStore, StoreError};

impl Admins {
    /// What `oid` says as far as it is `wanted`, if who it names as its author signed it with a key
    /// that goes with the role `min` or a higher one; also which role that is. Its content is
    /// checked without decoding it, so this can be asked about an object that is
    /// [not read](ObjectStore::unread). If there are several copies, any of them may have the
    /// signature.
    ///
    /// If somebody with such a key signed the object, but this is not what it said, that is an
    /// error ([`StoreError::Corrupt`]): nobody can tell what it was.
    pub fn vouched_outline(
        &self,
        store: &ObjectStore,
        oid: &str,
        min: &RoleName,
        wanted: &Wanted,
    ) -> Result<Option<(Outline, RoleName)>, StoreError> {
        let kind = type_of(oid).unwrap_or_default();
        let author = author_field(kind);
        let mut inner = wanted.inner.to_vec();
        inner.extend(author.map(|field| (field, "id")));
        let wanted = &Wanted {
            inner: &inner,
            ..*wanted
        };
        let mut copies = vec![store.read_raw(oid)?];
        copies.extend(store.packed_bytes(oid)?);
        let mut changed = false;
        for raw in copies {
            // First, so that nobody else gets the content looked at.
            let sig = signature_in(&raw).filter(|sig| self.anybody_signed(oid, sig, min));
            let Some(sig) = sig else {
                continue;
            };
            let outline = Outline::with(kind, &raw, wanted);
            let Some(outline) = outline.filter(|outline| outline.oid == oid) else {
                changed = true;
                continue;
            };
            let by = match author {
                Some(field) => outline.inner.get(&(field.to_owned(), "id".to_owned())),
                None => outline.texts.get("by"),
            };
            let role = by.and_then(|by| self.role_of(by, oid, &sig));
            if let Some(role) = role.filter(|role| role_weight(role) >= role_weight(min)) {
                return Ok(Some((outline, role)));
            }
        }
        match changed {
            true => Err(StoreError::Corrupt {
                oid: oid.to_owned(),
                reason: "not what a member signed".into(),
            }),
            false => Ok(None),
        }
    }
}

/// What the signature and the content of a stored redaction, checked without decoding it, tell.
#[derive(Debug, PartialEq)]
pub(crate) enum Checked {
    /// No admin signed it, so it is not known to be a redaction that counts.
    Unsigned,
    /// An admin signed a redaction with this oid, and this is not what it said.
    Changed,
    /// An admin signed it, and this is what it said.
    Signed {
        /// The fields that are texts.
        texts: Value,
        /// Whether that is the admin it names.
        by_named: bool,
    },
}

/// Looks at redactions that are not read like others.
pub(crate) struct Unread<'a> {
    store: &'a ObjectStore,
    admins: &'a Admins,
    /// The objects that may have more than one copy.
    several: OnceCell<BTreeSet<String>>,
}

impl<'a> Unread<'a> {
    pub fn new(store: &'a ObjectStore, admins: &'a Admins) -> Self {
        Self {
            store,
            admins,
            several: OnceCell::new(),
        }
    }

    /// Check `raw`, a copy of the redaction `oid`. The signature comes first: whoever has none does
    /// not get the content looked at.
    fn check(&self, oid: &str, raw: &[u8]) -> Checked {
        let Some(sig) = signature_in(raw).filter(|sig| self.admins.any_signed_oid(oid, sig)) else {
            return Checked::Unsigned;
        };
        match Outline::of("redaction", raw).filter(|outline| outline.oid == oid) {
            None => Checked::Changed,
            Some(Outline { texts, .. }) => Checked::Signed {
                by_named: texts
                    .get("by")
                    .is_some_and(|by| self.admins.signed_oid(by, oid, &sig)),
                texts: Value::Obj(texts.into_iter().map(|(k, v)| (k, v.into())).collect()),
            },
        }
    }

    /// Whether the admin that `red`, a redaction that was decoded, names signed it.
    pub fn is_authorized(&self, red: &Value) -> bool {
        let by = red.str_field("by");
        by.is_some_and(|by| self.admins.signed(by, "redaction", red))
    }

    /// Check the redaction `oid`, of which `raw` is the copy that is read. If there are others, any
    /// of them may be the one that an admin signed.
    pub fn stored(&self, oid: &str, raw: &[u8]) -> Result<Checked, StoreError> {
        let mut found = self.check(oid, raw);
        if matches!(found, Checked::Signed { .. }) {
            return Ok(found);
        }
        if self.several.get().is_none() {
            _ = self.several.set(self.store.with_several_copies()?);
        }
        if self.several.get().is_some_and(|oids| oids.contains(oid)) {
            for raw in self.store.packed_bytes(oid)? {
                match self.check(oid, &raw) {
                    Checked::Unsigned => {}
                    Checked::Changed => found = Checked::Changed,
                    signed => return Ok(signed),
                }
            }
        }
        Ok(found)
    }

    /// Check what is stored as `stray`, one of [`strays`](ObjectStore::strays): the oid of the
    /// redaction it is or was, if it is one that an admin signed.
    pub fn stray(&self, stray: &str, raw: &[u8]) -> Option<(String, Checked)> {
        let name = stray.rsplit('/').next().unwrap_or(stray).to_lowercase();
        let oids = [oid_written_in(raw), Some(name)];
        let oids = oids.into_iter().flatten();
        oids.filter(|oid| is_oid(oid) && has_type(oid, "redaction"))
            .map(|oid| {
                let checked = self.check(&oid, raw);
                (oid, checked)
            })
            .find(|(_, checked)| *checked != Checked::Unsigned)
    }

    /// [`stray`](Self::stray) for all of them, each with where it is.
    pub fn strays(&self) -> Result<Vec<(String, String, Checked)>, StoreError> {
        let mut found = Vec::new();
        for stray in self.store.strays()? {
            let file = self.store.objects_dir().join(format!("{stray}.json"));
            // `None` if it was deleted meanwhile.
            let checked = read_opt(&file)?.and_then(|raw| self.stray(&stray, &raw));
            found.extend(checked.map(|(oid, checked)| (stray, oid, checked)));
        }
        Ok(found)
    }
}
