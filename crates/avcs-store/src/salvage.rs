//! Getting a store to pass [`fsck`](ObjectStore::fsck) again after files in it were damaged or
//! moved around.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::PoisonError;

use crate::condition::{Condition, condition, is_evicted, object_in};
use crate::error::AtPath;
use crate::fsck::misplaced;
use crate::fsio::{is_taken, mkdir, random, read_opt, read_text};
use crate::leftovers::needs_signature;
use crate::lock::LockGuard;
use crate::oid::{has_type, is_oid};
use crate::orphan::{Identity, Orphan, Vacated};
use crate::pack::{Line, Record, Sorted, pack_number, records, sort_out, sound_lines};
use crate::store::{Judge, Prepared, Put, decode_object, evictions};
use crate::unread::Unread;
use crate::{ObjectStore, StoreError};

/// Where the files go that were replaced, under the store root. Nothing reads them there.
pub(crate) const DAMAGED: &str = "damaged";

/// What [`ObjectStore::salvage`] did, and what it had to leave.
///
/// A file stays as it is, and so does what [`fsck`](ObjectStore::fsck) says about it, as long as
/// anything of it is in [`memberships`](Self::memberships), [`missing`](Self::missing),
/// [`unconfirmed`](Self::unconfirmed) or [`unnamed`](Self::unnamed).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use = "it tells what is still missing"]
pub struct Salvage {
    /// How many copies of objects were in damaged packs or out of place and are where they are
    /// found now.
    pub recovered: usize,
    /// Where the files are that were replaced. They are for a person to look into and to delete.
    /// **Content that was evicted since may still be in them.**
    pub set_aside: Vec<PathBuf>,
    /// Memberships of which there is no copy that a root signed. **Each may be a revocation**, so
    /// get these from a peer again before all else, and decide about them one by one. They are in
    /// none of the other lists. As long as any pack is damaged, this has every one that the store
    /// or the object log names.
    pub memberships: Vec<String>,
    /// Other objects of which there is no copy. Get them from a peer again. If an
    /// index does not tell all that was in its pack, this has every object that the object log
    /// names and that is not there, except blobs. Some may have been deleted on purpose.
    pub missing: Vec<String>,
    /// Other objects of which there is a copy, but none with a signature that is confirmed, so the
    /// damaged one may have had it. Get them from a peer again. Those that
    /// never had a signature stay here, until a person gives them up. If an index does not tell all
    /// that was in its pack, this has all such objects of the store, which can be many.
    pub unconfirmed: Vec<String>,
    /// The files of packs with objects that nobody can tell the oids of: the index, or the pack if
    /// it has none.
    pub unnamed: Vec<String>,
    /// Blobs that were found out of place or in a pack only and that a redaction or an undo names,
    /// or one that cannot be read may name. They were not put in their place, as that could undo an eviction.
    /// The files are in [`set_aside`](Self::set_aside), and nothing tells of them later. To
    /// have the content back, store the blob again.
    pub withheld: Vec<String>,
    /// Blobs like those in [`withheld`](Self::withheld), but which are still read, from another
    /// pack. Setting them aside changed nothing about that. Redactions take effect once they are applied;
    /// for a blob that an undo names, put the mark in its place again, with
    /// [`purged_stub`](crate::redaction::purged_stub) and
    /// [`overwrite_at`](ObjectStore::overwrite_at).
    pub still_read: Vec<String>,
}

impl Salvage {
    /// Whether nothing had to be left.
    pub fn is_complete(&self) -> bool {
        let open = [&self.memberships, &self.missing, &self.unconfirmed];
        open.iter().all(|oids| oids.is_empty()) && self.unnamed.is_empty()
    }
}

/// What is left of a damaged pack.
#[derive(Default)]
struct Remains {
    /// The copies that count, as they are stored.
    good: Vec<(String, Vec<u8>)>,
    /// The objects that were there, or may have been, and of which no copy there counts.
    lost: BTreeSet<String>,
    /// Whether there were more.
    unnamed: bool,
    /// Whether the index does not tell all that was there, so that only the pack does.
    untold: bool,
}

/// What a person decided, and who vouches for what.
struct Terms<'a> {
    judge: Judge<'a>,
    given_up: &'a HashSet<&'a str>,
}

impl ObjectStore {
    /// Replace damaged packs by new ones with what can be read of them, and put objects that are
    /// not in their place there. The files that were replaced are not deleted, but moved to
    /// `damaged/` in the store root.
    ///
    /// For a person to call if [`fsck`](Self::fsck) finds damage, while nobody else uses the store.
    /// Give the store its root keys first, by [`with_roots`](Self::with_roots); without them, no
    /// signature is confirmed. Then
    ///
    /// 1. call this with nothing in `give_up`;
    /// 2. store the objects that [`Salvage`] lists again, from a peer, and call this again;
    /// 3. if nobody has them, decide about each one that is left, and call this with those in
    ///    `give_up`: oids, and file names for [`Salvage::unnamed`];
    /// 4. open the store from the start: [`remove_leftovers`](Self::remove_leftovers),
    ///    [`compare_copies`](Self::compare_copies), [`fsck`](Self::fsck) with `rebuild`,
    ///    [`apply_redactions`](crate::redaction::apply_redactions), and `remove_leftovers` again.
    ///    Until redactions are applied, content that was evicted may be read again.
    ///
    /// **Giving up a membership can bring a revoked key back**, as it may have been the revocation.
    ///
    /// Only files that nothing is missing of are replaced, so this never hides that something is.
    /// It can be repeated at any time. After it failed or was killed on the way, call it again with
    /// the same `give_up`. It may list more than before then, of the pack that it was replacing;
    /// add that, and it ends.
    ///
    /// After putting a pack back, start again with nothing in `give_up`: what was given up was
    /// about another file.
    ///
    /// It takes three to four times as much memory as the largest pack that it has to replace.
    ///
    /// A damaged object in its place is left there: storing it again replaces it, and
    /// [`Put::unreadable`](crate::Put::unreadable) tells about those where that is not so.
    pub fn salvage(&self, give_up: &[String]) -> Result<Salvage, StoreError> {
        let given_up: HashSet<&str> = give_up.iter().map(String::as_str).collect();
        let mut done = Salvage::default();
        // Files may have come or gone since they were read.
        *self.packs.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.keep_names_taken()?;
        let mut packs = self.index_files()?;
        let judge = Judge::without(self, &given_up)?;
        for orphan in self.orphans()? {
            if self.look_at_orphan(&judge, &orphan)? == Orphan::Unique {
                packs.push(orphan);
            }
        }
        for name in packs {
            // Losing the lock on the way takes a suspended process, so this ends.
            while !self.salvage_pack(&self.lock_copies()?, &name, &given_up, &mut done)? {}
        }
        for stray in self.strays()? {
            self.salvage_stray(&stray, &given_up, &mut done)?;
        }
        // Another pack may have been replaced since, so only now can it be told.
        for oid in std::mem::take(&mut done.withheld) {
            match self.get(&oid).is_ok_and(|blob| !is_evicted(&blob)) {
                true => done.still_read.push(oid),
                false => done.withheld.push(oid),
            }
        }
        for oids in [&mut done.missing, &mut done.unconfirmed] {
            let members = oids.extract_if(.., |oid| has_type(oid, "membership"));
            done.memberships.extend(members);
        }
        for oids in [
            &mut done.memberships,
            &mut done.missing,
            &mut done.unconfirmed,
            &mut done.withheld,
            &mut done.still_read,
        ] {
            oids.sort();
            oids.dedup();
        }
        Ok(done)
    }

    /// Replace the pack with the file `name`, which is its index or, if it has none, the pack
    /// itself, if it is damaged and nothing is missing of it.
    /// Returns `false` if the lock was lost before that was done.
    fn salvage_pack(
        &self,
        lock: &LockGuard,
        name: &str,
        given_up: &HashSet<&str>,
        done: &mut Salvage,
    ) -> Result<bool, StoreError> {
        let file = self.root.join("packs").join(name);
        let (index, pack) = (file.with_extension("idx"), file.with_extension("pack"));
        // Before it is read, so that what comes later is not taken for it.
        let was = Identity::of(&pack)?;
        // What was set aside before may have had a membership.
        let terms = Terms {
            judge: Judge::without(self, given_up)?,
            given_up,
        };
        let Some(remains) = self.examine(&terms.judge, &index, &pack)? else {
            return Ok(true);
        };
        let mut good: HashMap<&str, Vec<&[u8]>> = HashMap::new();
        for (oid, raw) in &remains.good {
            good.entry(oid).or_default().push(raw);
        }
        let here = |oid: &str| good.get(oid).map_or(&[][..], Vec::as_slice);
        let mut complete = true;
        for oid in &remains.lost {
            complete &= self.is_there(&terms, oid, Some(&pack), here(oid), done)?;
        }
        // Whoever gave up what its index does not tell need not do so again once that is set aside.
        let names = [&index, &pack].map(|file| file_name(file));
        let is_given_up = names.iter().any(|name| given_up.contains(name.as_str()));
        if remains.unnamed && !is_given_up {
            done.unnamed.push(name.to_owned());
            complete = false;
        }
        // A name in the index can be wrong as well, so the memberships are always looked at.
        let mut known: BTreeSet<String> = self.list_oids(None)?.into_iter().collect();
        known.extend(self.logged_objects()?.into_iter().flatten());
        known.retain(|oid| {
            is_oid(oid)
                && !has_type(oid, "blob")
                && !remains.lost.contains(oid)
                && (remains.untold || has_type(oid, "membership"))
        });
        for oid in &known {
            // Another copy than the one that was lost does not make up for its signature.
            complete &= self.is_there(&terms, oid, Some(&pack), here(oid), done)?;
        }
        if !complete {
            return Ok(true);
        }
        // The new pack comes after all others. What hid a copy of this one has to go on doing so,
        // so it comes once more after that.
        let number = pack_number(name).unwrap_or_default();
        let withheld = self.withheld_among(&remains.good)?;
        let (mut copies, mut hiding) = (Vec::new(), Vec::new());
        for (oid, raw) in remains.good {
            if withheld.contains(&oid) {
                continue;
            }
            match self.newer_copy(&oid, number)? {
                Some(newer) if newer == raw => {}
                newer => {
                    hiding.extend(newer.map(|newer| (oid.clone(), newer)));
                    copies.push((oid, raw));
                }
            }
        }
        // This takes the next number also if there is nothing to write: no other pack may ever get
        // the name of this one.
        let (_, base) = self.reserve_pack()?;
        let above = match hiding.is_empty() {
            true => None,
            false => Some((self.reserve_pack()?.1, &hiding)),
        };
        // The last one first: until then it only repeats what is there.
        for (base, copies) in above.into_iter().chain([(base, &copies)]) {
            if copies.is_empty() {
                continue;
            }
            let (mut data, mut lines) = (Vec::new(), String::new());
            for (oid, raw) in copies {
                lines.push_str(&format!("{oid} {} {}\n", data.len(), raw.len()));
                data.extend(raw);
            }
            self.disk
                .write_atomic(&base.with_extension("pack"), &data)?;
            step::reached();
            // Another pack may have come since, with better copies.
            if !lock.is_held() {
                self.empty_pack(&base.with_extension("pack"))?;
                return Ok(false);
            }
            self.disk
                .write_atomic(&base.with_extension("idx"), lines.as_bytes())?;
            step::reached();
        }
        // Without it, the files may be those of somebody else by now.
        if !lock.is_held() {
            return Ok(false);
        }
        if was.is_none() {
            self.take_name(&pack)?;
            step::reached();
        }
        // Without its index a pack does not count.
        self.set_aside(&index, &file_name(&index), done)?;
        step::reached();
        if let Some(was) = was {
            match self.vacate(&pack, &was)? {
                Vacated::Moved(to) => done.set_aside.push(to),
                Vacated::Changed => return Ok(false),
            }
            step::reached();
        }
        done.recovered += copies.len();
        done.withheld.extend(withheld);
        Ok(true)
    }

    /// The blobs among `copies`, which are from a pack, that may have been evicted since.
    fn withheld_among(&self, copies: &[(String, Vec<u8>)]) -> Result<BTreeSet<String>, StoreError> {
        let is_blob = |oid: &str| has_type(oid, "blob");
        let mut blobs = BTreeSet::new();
        for (oid, _) in copies.iter().filter(|(oid, _)| is_blob(oid)) {
            // What is in its place is what is read.
            if !is_taken(&self.path_for(oid)?) {
                blobs.insert(oid.clone());
            }
        }
        if blobs.is_empty() {
            return Ok(blobs);
        }
        // What names them may be in the same pack.
        let others = copies.iter().filter(|(oid, _)| !is_blob(oid));
        let others: Vec<_> = others
            .filter_map(|(oid, raw)| decode_object(raw, oid).ok())
            .collect();
        let here = evictions(&others);
        let mut withheld = BTreeSet::new();
        for oid in blobs {
            if here.contains(&oid) || self.may_be_evicted(&oid)? {
                withheld.insert(oid);
            }
        }
        Ok(withheld)
    }

    /// Look at everything in a pack. `None` if there is nothing wrong with it. One that is there
    /// without its index always counts as damaged.
    fn examine(
        &self,
        judge: &Judge,
        index: &Path,
        pack: &Path,
    ) -> Result<Option<Remains>, StoreError> {
        // Without the pack, all that the index names is lost.
        let data = read_opt(pack)?.unwrap_or_default();
        if is_taken(index) {
            let (remains, fits) = self.sort_remains(judge, &read_text(index)?, &data)?;
            let healthy = fits && remains.lost.is_empty() && !remains.unnamed;
            return Ok((!healthy).then_some(remains));
        }
        // Whether the pack tells all that was in it is up to the pack alone. One that was set aside
        // may be of another pack, so it can only add to what there should be.
        let (mut remains, _) = self.sort_remains(judge, "", &data)?;
        if let Some(text) = self.index_set_aside(index, &data)? {
            let (more, _) = self.sort_remains(judge, &text, &data)?;
            let known: HashSet<&String> = remains.good.iter().map(|(oid, _)| oid).collect();
            let good = more.good.into_iter();
            let good: Vec<_> = good.filter(|(oid, _)| !known.contains(oid)).collect();
            remains.good.extend(good);
            remains.lost.extend(more.lost);
        }
        Ok(Some(remains))
    }

    /// What is left of a pack with the content `data` and the index `text`, and whether the two
    /// fit.
    fn sort_remains(
        &self,
        judge: &Judge,
        text: &str,
        data: &[u8],
    ) -> Result<(Remains, bool), StoreError> {
        let at = |offset: u64, length: u64| {
            let end = offset.checked_add(length)?;
            data.get(usize::try_from(offset).ok()?..usize::try_from(end).ok()?)
        };
        let mut remains = Remains::default();
        let size = data.len() as u64;
        let sound = sound_lines(text, Some(size));
        let is_sound = sound.is_some();
        let Sorted {
            found,
            doubtful,
            fits,
        } = match sound {
            Some(lines) => Sorted {
                found: lines
                    .iter()
                    .map(|l| (l.name.to_owned(), l.offset, l.length))
                    .collect(),
                ..Sorted::default()
            },
            None => sort_out(text, data),
        };
        for (oid, offset, length) in found {
            match at(offset, length) {
                Some(raw) if !matches!(condition(&oid, raw), Condition::Damaged(_)) => {
                    remains.good.push((oid, raw.to_owned()));
                }
                raw => {
                    // Either the name is wrong or something else was stored under it, which is not
                    // to be told. So both count.
                    let other = raw.and_then(|raw| Some((object_in(raw)?, raw.to_owned())));
                    remains.good.extend(other);
                    remains.lost.insert(oid);
                }
            }
        }
        for (oid, place) in doubtful {
            let raw = place.and_then(|(offset, length)| at(offset, length));
            if let Some(raw) = raw.filter(|raw| condition(&oid, raw) == Condition::Good)
                && (!needs_signature(&oid) || judge.confirms(&oid, &decode_object(raw, &oid)?)?)
            {
                remains.good.push((oid, raw.to_owned()));
                continue;
            }
            remains.lost.insert(oid);
        }
        if !is_sound {
            // What the index does not name the pack may, and the other way round.
            let (records, end) = records(data);
            let good: HashSet<&str> = remains.good.iter().map(|(oid, _)| oid.as_str()).collect();
            let mut all_named = end == data.len();
            for r in records.iter().filter(|r| !r.intact) {
                match &r.name {
                    Some(name) if is_oid(name) && !good.contains(name.as_str()) => {
                        remains.lost.insert(name.clone());
                    }
                    Some(name) if is_oid(name) => {}
                    // It was never an object, and is just what was stored.
                    Some(name) if matches!(condition(name, r.raw(data)), Condition::Foreign(_)) => {
                    }
                    _ => all_named = false,
                }
            }
            let lines: Vec<&str> = text.split_terminator('\n').collect();
            let ends = lines.iter().filter_map(|line| Line::parse(line)?.end());
            let end = ends.max().unwrap_or_default();
            // An index that has a place for everything names everything, even if it is not there.
            remains.untold = sound_lines(text, None).is_none() || end < size;
            let by_pack = all_named && end <= size && lines.len() <= records.len();
            remains.unnamed = remains.untold && !by_pack;
        }
        Ok((remains, is_sound || fits))
    }

    /// What the index that was set aside of the pack with this content says, if it can be one of it:
    /// it may tell what else was there.
    fn index_set_aside(&self, index: &Path, data: &[u8]) -> Result<Option<String>, StoreError> {
        let name = index.file_name().unwrap_or_default();
        let file = self.root.join(DAMAGED).join(name);
        if !is_taken(&file) {
            return Ok(None);
        }
        let text = read_text(&file)?;
        let lines = text.split('\n').filter_map(Line::parse);
        let places: BTreeMap<u64, u64> = lines.filter_map(|l| Some((l.offset, l.end()?))).collect();
        let contradicts = |r: &Record| {
            let (start, end) = r.place();
            let last = places.range(..end).next_back();
            last.is_some_and(|(&from, &to)| to > start && (from, to) != (start, end))
        };
        let (records, _) = records(data);
        Ok((!records.iter().any(contradicts)).then_some(text))
    }

    /// Whether the store can do without a damaged copy of `oid`: there is another one that is as
    /// good for sure, or a person gave it up. If not, `done` gets it. Of the pack `except` nothing
    /// counts but the copies `here`.
    fn is_there(
        &self,
        terms: &Terms,
        oid: &str,
        except: Option<&Path>,
        here: &[&[u8]],
        done: &mut Salvage,
    ) -> Result<bool, StoreError> {
        if terms.given_up.contains(oid) {
            return Ok(true);
        }
        let mut copies: Vec<Vec<u8>> = read_opt(&self.loose_path(oid)?)?.into_iter().collect();
        for loc in self.packed_places(oid)? {
            if Some(loc.file.as_path()) != except {
                copies.extend(read_place(loc.read(oid))?);
            }
        }
        copies.extend(here.iter().map(|raw| raw.to_vec()));
        copies.retain(|raw| !matches!(condition(oid, raw), Condition::Damaged(_)));
        if copies.is_empty() {
            done.missing.push(oid.to_owned());
            return Ok(false);
        }
        if !needs_signature(oid) {
            return Ok(true);
        }
        for raw in &copies {
            if let Ok(value) = decode_object(raw, oid)
                && terms.judge.confirms(oid, &value)?
            {
                return Ok(true);
            }
        }
        done.unconfirmed.push(oid.to_owned());
        Ok(false)
    }

    /// The copy of `oid` that is read from the packs after the one with this number, if any.
    fn newer_copy(&self, oid: &str, number: u64) -> Result<Option<Vec<u8>>, StoreError> {
        for loc in self.packed_places(oid)?.iter().rev() {
            let file = loc.file.file_name().unwrap_or_default().to_string_lossy();
            if pack_number(&file).is_none_or(|n| n <= number) {
                continue;
            }
            let copy = read_place(loc.read(oid))?;
            let copy = copy.filter(|raw| !matches!(condition(oid, raw), Condition::Damaged(_)));
            if copy.is_some() {
                return Ok(copy);
            }
        }
        Ok(None)
    }

    /// Put the object in the file `stray`, one of [`strays`](Self::strays), in its place if there is
    /// no better copy, and set the file aside. What was never an object stays, and a blob that may
    /// have been evicted is only set aside.
    fn salvage_stray(
        &self,
        stray: &str,
        given_up: &HashSet<&str>,
        done: &mut Salvage,
    ) -> Result<(), StoreError> {
        let file = self.objects_dir().join(format!("{stray}.json"));
        let Some(raw) = read_opt(&file)? else {
            return Ok(());
        };
        let judge = Judge::without(self, given_up)?;
        let unread = judge.admins()?.map(|admins| Unread::new(self, admins));
        let Some((oid, _)) = misplaced(stray, &raw, unread.as_ref()) else {
            return Ok(());
        };
        if object_in(&raw).is_some() {
            if has_type(&oid, "blob") && !self.has(&oid)? && self.may_be_evicted(&oid)? {
                self.set_aside(&file, &format!("{stray}.json"), done)?;
                done.withheld.push(oid);
                return Ok(());
            }
            let object = Prepared {
                oid: oid.clone(),
                value: decode_object(&raw, &oid)?,
            };
            let put = self.put_prepared(std::slice::from_ref(&object), |_| ())?;
            let is_new = |p: &&Put| p.refused.is_none() && (!p.existed || p.replaced);
            done.recovered += put.iter().filter(is_new).count();
            step::reached();
            // It may have taken a copy like this one to know who is an admin.
            if self.get(&oid).is_ok_and(|there| there == object.value) {
                return self.set_aside(&file, &format!("{stray}.json"), done);
            }
        }
        let terms = Terms {
            judge: Judge::without(self, given_up)?,
            given_up,
        };
        match self.is_there(&terms, &oid, None, &[], done)? {
            true => self.set_aside(&file, &format!("{stray}.json"), done),
            false => Ok(()),
        }
    }

    /// Move `file` to where nothing reads it, under a name like `name`.
    fn set_aside(&self, file: &Path, name: &str, done: &mut Salvage) -> Result<(), StoreError> {
        let to = self.place_aside(name)?;
        match fs::rename(file, &to) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            moved => moved.at(file)?,
        }
        for file in [&to, file] {
            file.parent()
                .map_or(Ok(()), |dir| self.disk.sync_dir(dir))?;
        }
        done.set_aside.push(to);
        Ok(())
    }

    /// Where a file can go that is set aside, under a name like `name`. Nothing is there yet.
    pub(crate) fn place_aside(&self, name: &str) -> Result<PathBuf, StoreError> {
        let dir = self.root.join(DAMAGED);
        mkdir(&dir)?;
        self.disk.sync_dir(&self.root)?;
        let name = name.replace(['/', '\\'], "-");
        let mut to = dir.join(&name);
        while is_taken(&to) {
            to = dir.join(format!("{}-{name}", random()));
        }
        Ok(to)
    }
}

fn file_name(file: &Path) -> String {
    let name = file.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

/// What was read from a pack, or `None` if it is not there.
fn read_place(read: Result<Vec<u8>, StoreError>) -> Result<Option<Vec<u8>>, StoreError> {
    match read {
        Err(StoreError::Corrupt { .. }) => Ok(None),
        Err(StoreError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(None),
        raw => raw.map(Some),
    }
}

#[cfg(not(test))]
mod step {
    pub(super) fn reached() {}
}

#[cfg(test)]
use crate::leftovers::step;

#[cfg(test)]
mod tests {
    use avcs_core::identity::{Keypair, PublicKey, generate_keypair, sign_message};
    use avcs_core::{Value, encode_cbor};

    use super::*;
    use crate::fsio::{EXCHANGE, Exchange, names};
    use crate::membership::Admins;
    use crate::orphan::size_of;

    fn copy_all(from: &Path, to: &Path) {
        fs::create_dir_all(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let path = entry.unwrap().path();
            let to = to.join(path.file_name().unwrap());
            match path.is_dir() {
                true => copy_all(&path, &to),
                false => _ = fs::copy(&path, to).unwrap(),
            }
        }
    }

    /// The oid and the stored bytes of `json`, signed by `key` if there is one.
    fn stored(json: &str, key: Option<&Keypair>) -> (String, Vec<u8>) {
        let mut object = ObjectStore::prepare(&Value::from_json(json).unwrap()).unwrap();
        if let (Some(key), Value::Obj(map)) = (key, &mut object.value) {
            let sig = sign_message(&key.private_key, &object.oid).unwrap();
            let sig = format!(r#"{{"keyId":"k","sig":"{sig}"}}"#);
            map.insert("sig".into(), Value::from_json(&sig).unwrap());
        }
        (object.oid, encode_cbor(&object.value).unwrap())
    }

    /// Call `act`, and leave a copy of the store in `live` in `stops` for every point where that may
    /// be stopped, and one from before.
    fn stopped<T>(live: &Path, stops: &Path, how: Exchange, act: impl FnOnce() -> T) -> T {
        copy_all(live, &stops.join("0"));
        let (mut point, to, from) = (0, stops.to_owned(), live.to_owned());
        EXCHANGE.set(how);
        step::on(move || {
            point += 1;
            copy_all(&from, &to.join(point.to_string()));
        });
        let done = act();
        step::off();
        EXCHANGE.set(Exchange::Real);
        done
    }

    /// The copies that [`stopped`] left, without the locks.
    fn stops_in(stops: &Path) -> Vec<PathBuf> {
        let stops = fs::read_dir(stops).unwrap().map(|e| e.unwrap().path());
        let stops: Vec<_> = stops.collect();
        for stop in &stops {
            let _ = fs::remove_dir_all(stop.join(".avcs/locks"));
        }
        stops
    }

    /// The reference implementation counts the packs to find the name of the next one.
    fn assert_no_name_is_free(stop: &Path) {
        let packs = names(&stop.join(".avcs/packs"), false).unwrap();
        let packs = packs.iter().filter(|name| name.ends_with(".pack"));
        let last = packs.clone().filter_map(|name| pack_number(name)).max();
        assert_eq!(packs.count() as u64, last.unwrap() + 1, "{stop:?}");
    }

    /// The content of all files that were set aside.
    fn kept(store: &ObjectStore) -> Vec<Vec<u8>> {
        let dir = store.root().join(DAMAGED);
        let files = names(&dir, false).unwrap().into_iter();
        files.map(|f| fs::read(dir.join(f)).unwrap()).collect()
    }

    const WAYS: [Exchange; 3] = [Exchange::Real, Exchange::Refused, Exchange::Pretended];

    type Stored = (String, Vec<u8>);

    /// A store with two damaged packs, of which the later one has the better copy, and a file out of
    /// place.
    struct Scene {
        roots: [PublicKey; 1],
        /// Can be read once all is done.
        there: Vec<Stored>,
        revoked: Stored,
        bare: Stored,
        gone: Stored,
    }

    impl Scene {
        fn open(&self, dir: &Path) -> ObjectStore {
            ObjectStore::new(dir).with_roots(self.roots)
        }

        fn new(live: &Path) -> Self {
            let root = generate_keypair().unwrap();
            let key = generate_keypair().unwrap().public_key.replace('\n', "\\n");
            let member = |rest: &str, signer| {
                let json = format!(
                    r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{key}"{rest}}}"#
                );
                stored(&json, signer)
            };
            let granted = member("", Some(&root));
            let (revoked, bare) = (
                member(r#","revokedAt":"t""#, Some(&root)),
                member(r#","revokedAt":"t""#, None),
            );
            let note = stored(r#"{"type":"note"}"#, None);
            // Nothing but the pack it is in tells that it never had a signature.
            let plain = stored(r#"{"type":"operation","n":1}"#, None);
            let gone = (stored(r#"{"type":"note","n":1}"#, None).0, vec![0xff; 9]);
            let store = ObjectStore::new(live);
            store.init().unwrap();
            for (n, objects) in [
                vec![&granted, &bare, &gone],
                vec![&revoked, &note, &plain, &gone],
            ]
            .into_iter()
            .enumerate()
            {
                let (mut data, mut index) = (Vec::new(), String::new());
                for (oid, raw) in objects {
                    index += &format!("{oid} {} {}\n", data.len(), raw.len());
                    data.extend(raw);
                }
                let base = store.root().join(format!("packs/pack-{n}"));
                mkdir(base.parent().unwrap()).unwrap();
                fs::write(base.with_extension("pack"), data).unwrap();
                fs::write(base.with_extension("idx"), index).unwrap();
            }
            let stray = stored(r#"{"type":"note","n":2}"#, None);
            let file = store.objects_dir().join(format!("{}.json", stray.0));
            fs::write(file, &stray.1).unwrap();
            Self {
                roots: [PublicKey::from_pem(&root.public_key).unwrap()],
                there: vec![granted, revoked.clone(), note, plain, stray],
                revoked,
                bare,
                gone,
            }
        }
    }

    #[test]
    fn salvaging_goes_on_after_it_was_stopped_anywhere() {
        let top = std::env::temp_dir().join(format!("avcs-rs-salvage-{}", std::process::id()));
        for how in WAYS {
            let dir = top.join(format!("{how:?}"));
            let (live, stops) = (dir.join("live"), dir.join("stops"));
            let scene = Scene::new(&live);
            let give_up = [scene.gone.0.clone()];
            let store = scene.open(&live);
            let done = stopped(&live, &stops, how, || store.salvage(&give_up));
            assert!(done.unwrap().is_complete());
            let stops = stops_in(&stops);
            assert!(stops.len() >= 12, "{}", stops.len());

            for stop in stops.iter().chain([&live]) {
                assert_no_name_is_free(stop);
                let store = scene.open(stop);
                _ = store.remove_leftovers(std::time::Duration::ZERO).unwrap();
                assert_no_name_is_free(stop);
                // At no point does the revocation go out of sight.
                assert!(Admins::load(&store).is_ok_and(|a| a.is_empty()), "{stop:?}");
                let (oid, raw) = &scene.revoked;
                assert_eq!(&store.read_raw(oid).unwrap(), raw, "{stop:?}");
                // It may ask more than before, but once is enough.
                let mut give_up = give_up.to_vec();
                let done = store.salvage(&give_up).unwrap();
                assert!(done.memberships.is_empty(), "{stop:?} {done:?}");
                give_up.extend([done.missing, done.unconfirmed, done.unnamed].concat());
                assert!(store.salvage(&give_up).unwrap().is_complete(), "{stop:?}");
                _ = store.remove_leftovers(std::time::Duration::ZERO).unwrap();
                assert!(store.compare_copies().unwrap().lost.is_empty());
                let report = store.fsck(true).unwrap();
                assert!(!report.is_damaged(), "{stop:?} {report:?}");
                assert!(Admins::load(&store).unwrap().is_empty());
                for (oid, raw) in &scene.there {
                    assert_eq!(&store.read_raw(oid).unwrap(), raw, "{stop:?}");
                }
                // The files that were there are kept as they were.
                let kept = kept(&store);
                for (_, raw) in scene.there.iter().chain([&scene.bare, &scene.gone]) {
                    let has = |data: &Vec<u8>| data.windows(raw.len()).any(|w| w == raw);
                    assert!(kept.iter().any(has), "{stop:?}");
                }
            }
        }
        fs::remove_dir_all(top).unwrap();
    }

    #[test]
    fn setting_an_unfinished_pack_aside_goes_on_after_it_was_stopped_anywhere() {
        let top = std::env::temp_dir().join(format!("avcs-rs-aside-{}", std::process::id()));
        for how in WAYS {
            let dir = top.join(format!("{how:?}"));
            let (live, stops) = (dir.join("live"), dir.join("stops"));
            let (oid, raw) = unfinished(&live);
            let store = ObjectStore::new(&live);
            let clean = || store.remove_leftovers(std::time::Duration::ZERO);
            assert_eq!(stopped(&live, &stops, how, clean).unwrap().removed, 1);
            let stops = stops_in(&stops);
            assert!(stops.len() >= 3, "{how:?} {}", stops.len());
            for stop in stops {
                assert_no_name_is_free(&stop);
                let store = ObjectStore::new(&stop);
                EXCHANGE.set(how);
                _ = store.remove_leftovers(std::time::Duration::ZERO).unwrap();
                EXCHANGE.set(Exchange::Real);
                let mut kept = kept(&store);
                kept.retain(|data| !data.is_empty());
                assert_eq!(kept, [&raw[..]], "{stop:?}");
                let pack = store.root().join("packs/pack-0.pack");
                assert_eq!(fs::read(pack).unwrap(), b"");
                assert_eq!(store.read_raw(&oid).unwrap(), raw);
                assert!(!store.fsck(false).unwrap().is_damaged());
            }
        }
        fs::remove_dir_all(top).unwrap();
    }

    #[test]
    fn the_name_of_a_pack_that_is_gone_is_taken_before_its_index_goes() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-gone-{}", std::process::id()));
        let (live, stops) = (dir.join("live"), dir.join("stops"));
        let store = ObjectStore::new(&live);
        store.init().unwrap();
        for n in 0..2 {
            let note = format!(r#"{{"type":"note","n":{n}}}"#);
            store.put(&Value::from_json(&note).unwrap()).unwrap();
            store.pack().unwrap();
        }
        let pack = store.root().join("packs/pack-0.pack");
        fs::remove_file(&pack).unwrap();
        let give_up = store.salvage(&[]).unwrap().missing;
        let done = stopped(&live, &stops, Exchange::Real, || store.salvage(&give_up));
        assert!(done.unwrap().is_complete());
        let mut looked = 0;
        for stop in stops_in(&stops) {
            if !stop.join(".avcs/packs/pack-0.idx").exists() {
                assert_no_name_is_free(&stop);
                looked += 1;
            }
        }
        assert!(looked > 0);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Make a store in `live` with an object that is in a pack without an index, too.
    fn unfinished(live: &Path) -> Stored {
        let store = ObjectStore::new(live);
        store.init().unwrap();
        let note = Value::from_json(r#"{"type":"note"}"#).unwrap();
        let oid = store.put(&note).unwrap();
        let raw = store.read_raw(&oid).unwrap();
        mkdir(&store.root().join("packs")).unwrap();
        fs::write(store.root().join("packs/pack-0.pack"), &raw).unwrap();
        (oid, raw)
    }

    /// For `test/cross`, which has the reference implementation go on right where this one was
    /// stopped. Next to each store is a list of what has to be in it.
    #[test]
    #[ignore = "writes to the directory AVCS_STOPS for another test"]
    fn leave_stores_that_were_stopped() {
        let top = PathBuf::from(std::env::var_os("AVCS_STOPS").unwrap());
        for how in [Exchange::Real, Exchange::Refused] {
            let dir = top.join(format!("{how:?}-salvage"));
            let live = dir.join("live");
            let scene = Scene::new(&live);
            let store = scene.open(&live);
            let give_up = [scene.gone.0.clone()];
            let done = stopped(&live, &dir.join("stops"), how, || store.salvage(&give_up));
            assert!(done.unwrap().is_complete());
            // What is out of place is not read before it is in its place.
            let there = &scene.there[..scene.there.len() - 1];
            let oids: Vec<_> = there.iter().map(|(oid, _)| oid.as_str()).collect();
            fs::write(dir.join("oids"), oids.join("\n")).unwrap();

            let dir = top.join(format!("{how:?}-aside"));
            let live = dir.join("live");
            let (oid, _) = unfinished(&live);
            let store = ObjectStore::new(&live);
            let clean = || store.remove_leftovers(std::time::Duration::ZERO);
            _ = stopped(&live, &dir.join("stops"), how, clean).unwrap();
            fs::write(dir.join("oids"), oid).unwrap();
        }
    }

    #[test]
    fn a_lock_that_is_lost_leaves_no_filled_pack_behind() {
        let dir = std::env::temp_dir().join(format!("avcs-rs-relock-{}", std::process::id()));
        let store = ObjectStore::new(&dir);
        store.init().unwrap();
        let (note, gone) = (
            stored(r#"{"type":"note"}"#, None),
            stored(r#"{"type":"note","n":1}"#, None).0,
        );
        let base = store.root().join("packs/pack-0");
        mkdir(base.parent().unwrap()).unwrap();
        fs::write(
            base.with_extension("pack"),
            [&note.1[..], &[0xff; 9]].concat(),
        )
        .unwrap();
        let len = note.1.len();
        let index = format!("{} 0 {len}\n{gone} {len} 9\n", note.0);
        fs::write(base.with_extension("idx"), index).unwrap();
        let (mut losses, locks) = (3, store.root().join("locks"));
        step::on(move || {
            if losses > 0 {
                losses -= 1;
                fs::remove_dir_all(locks.join("pack.lock")).unwrap();
            }
        });
        let done = store.salvage(&[gone]);
        step::off();
        assert!(done.unwrap().is_complete());
        let packs = store.root().join("packs");
        let files = names(&packs, false).unwrap();
        let filled = files
            .iter()
            .filter(|name| name.ends_with(".pack") && size_of(&packs.join(name)).unwrap() > 0);
        assert_eq!((filled.count(), files.len()), (1, 6), "{files:?}");
        assert_eq!(store.read_raw(&note.0).unwrap(), note.1);
        fs::remove_dir_all(dir).unwrap();
    }
}
