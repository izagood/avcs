//! Packfiles: many small objects folded into one file plus an `oid offset length` index.

use std::collections::btree_map::{BTreeMap, Entry};
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{MutexGuard, PoisonError};
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use avcs_core::{cbor_len, cbor_text, compute_oid, looks_like_cbor};
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::believed::{Known, is_record};
use crate::condition::{Condition, condition, is_copy};
use crate::error::AtPath;
use crate::fsio::{mkdir, names, random, read_opt, read_text};
use crate::leftovers::{Settled, aside_path, needs_roots, needs_signature, remove};
use crate::oid::{folded, has_type, is_oid};
use crate::orphan::size_of;
use crate::store::{Judge, decode_object};
use crate::{ObjectStore, StoreError};

/// A point in packing, for tests to step in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The lock is held, and nothing was looked at yet.
    Locked,
    /// No loose copy shadows a better one in a pack; they are read next.
    Reading,
    /// The loose copies were read.
    Read,
    /// The pack is complete.
    Written,
    /// The lock was still held and a loose copy is what is in the pack; it is moved aside next.
    Moving,
    /// It was moved.
    Moved,
}

/// How much [`ObjectStore::pack_up_to`] packs at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackLimit {
    /// The size of the pack. This bounds the memory it takes.
    pub bytes: usize,
    /// The number of objects in the pack. This bounds the time that others wait, as it grows with
    /// the number rather than with the size.
    pub objects: usize,
}

impl PackLimit {
    /// All at once.
    const NONE: Self = Self {
        bytes: usize::MAX,
        objects: usize::MAX,
    };
}

/// What [`ObjectStore::pack_up_to`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "it tells whether to call again"]
pub struct Packed {
    /// How many objects went into a new pack.
    pub packed: usize,
    /// Whether to call again, as there may be more to pack.
    pub more: bool,
}

impl Packed {
    /// The lock was lost, so nothing was packed.
    const AGAIN: Self = Self {
        packed: 0,
        more: true,
    };
    const NOTHING: Self = Self {
        packed: 0,
        more: false,
    };
}

#[derive(Debug, Clone)]
pub(crate) struct Loc {
    pub(crate) file: PathBuf,
    offset: u64,
    length: u64,
}

impl Loc {
    /// The bytes there, which are a copy of `oid`.
    pub(crate) fn read(&self, oid: &str) -> Result<Vec<u8>, StoreError> {
        let mut f = File::open(&self.file).at(&self.file)?;
        f.seek(SeekFrom::Start(self.offset)).at(&self.file)?;
        let mut buf = Vec::new();
        f.take(self.length).read_to_end(&mut buf).at(&self.file)?;
        if buf.len() as u64 != self.length {
            return Err(StoreError::Corrupt {
                oid: oid.to_owned(),
                reason: format!("packfile {} is cut short", self.file.display()),
            });
        }
        Ok(buf)
    }
}

/// The number of the pack that a file of this name belongs to.
pub(crate) fn pack_number(file: &str) -> Option<u64> {
    let stem = file.strip_prefix("pack-")?.split('.').next()?;
    stem.parse().ok()
}

/// The index files that were read and what they contain.
#[derive(Debug, Default)]
pub(crate) struct PackIndex {
    files: Vec<String>,
    /// What the directory looked like right before `files` were listed, if a later change is sure
    /// to show.
    stamp: Option<Stamp>,
    locs: BTreeMap<String, Loc>,
    /// Where the other copies are of objects that need a signature and are in several packs, the
    /// oldest first.
    older: BTreeMap<String, Vec<Loc>>,
    /// Objects that may be somewhere else, too, or only there, with where that is, the newest pack
    /// first; see [`ObjectStore::read_doubtful`].
    doubtful: BTreeMap<String, Vec<Loc>>,
    /// Those of `files` that do not fit their pack.
    damaged: Vec<String>,
    /// Those of `files` that fit their pack but name something that is not an object.
    foreign: Vec<String>,
}

impl PackIndex {
    fn contains(&self, oid: &str) -> bool {
        self.locs.contains_key(oid) || self.doubtful.contains_key(oid)
    }
}

/// Which directory it is and when it changed last. Every file that comes, goes or gets another name
/// changes that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    device: u64,
    inode: u64,
    /// When its list of files changed, in seconds and nanoseconds.
    modified: (i64, i64),
    /// When anything about it changed. Unlike `modified` nobody can set it.
    changed: (i64, i64),
}

impl Stamp {
    /// Some file systems count in steps as long as this, in seconds. A change within the same step
    /// as the one before does not show.
    const STEP: i64 = 2;

    /// The stamp of `dir` as it is now, or `None` if a change that comes after this may not show.
    ///
    /// This is for file systems of this machine. Whether one on the network tells every change of
    /// another machine at once was not looked at.
    #[cfg(unix)]
    fn of(dir: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let dir = fs::metadata(dir).ok()?;
        let stamp = Self {
            device: dir.dev(),
            inode: dir.ino(),
            modified: (dir.mtime(), dir.mtime_nsec()),
            changed: (dir.ctime(), dir.ctime_nsec()),
        };
        stamp.is_settled(now.as_secs() as i64).then_some(stamp)
    }

    #[cfg(not(unix))]
    fn of(_: &Path) -> Option<Self> {
        None
    }

    /// Whether a change at `now`, in seconds, or later has another time than the last one,
    /// however long the steps are. It has not if the last one is in the future.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn is_settled(&self, now: i64) -> bool {
        self.modified.0.max(self.changed.0) < now - Self::STEP
    }
}

/// A line of an index: a name, an offset and a length. The name is an oid unless something is
/// wrong.
#[derive(Clone, Copy)]
pub(crate) struct Line<'t> {
    pub(crate) name: &'t str,
    pub(crate) offset: u64,
    pub(crate) length: u64,
}

impl<'t> Line<'t> {
    pub(crate) fn parse(line: &'t str) -> Option<Self> {
        let number = |s: &str| match s.bytes().all(|b| b.is_ascii_digit()) {
            true => s.parse().ok(),
            false => None,
        };
        let mut columns = line.rsplitn(3, ' ');
        let (length, offset) = (number(columns.next()?)?, number(columns.next()?)?);
        let name = columns.next()?;
        Some(Self {
            name,
            offset,
            length,
        })
    }

    pub(crate) fn end(&self) -> Option<u64> {
        self.offset.checked_add(self.length)
    }
}

/// The lines of an index if all is well: each names an object, and these follow one another from
/// the start of the pack to its end, `size`, without a gap.
pub(crate) fn sound_lines(text: &str, size: Option<u64>) -> Option<Vec<Line<'_>>> {
    let mut next = 0;
    let mut lines = Vec::new();
    let all = match text {
        "" => "",
        _ => text.strip_suffix('\n')?,
    };
    for line in all.split('\n').filter(|_| !text.is_empty()) {
        let line = Line::parse(line)?;
        if !is_oid(line.name) || line.length == 0 || line.offset != next {
            return None;
        }
        next = line.end()?;
        lines.push(line);
    }
    size.is_none_or(|size| size == next).then_some(lines)
}

/// The oid that the content of `raw` has, if it is an object, and whether that is the one written
/// in it.
fn oid_in(raw: &[u8]) -> Option<(String, bool)> {
    let value = decode_object(raw, "").ok()?;
    let oid = compute_oid(value.str_field("type")?, value.as_obj()?).ok()?;
    let same = value.str_field("oid") == Some(&oid);
    Some((oid, same))
}

/// How many bytes the stored object at the start of `data` takes up.
pub(crate) fn object_len(data: &[u8]) -> Option<usize> {
    if looks_like_cbor(data) {
        return cbor_len(data).ok();
    }
    if data.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    let mut values = serde_json::Deserializer::from_slice(data).into_iter::<IgnoredAny>();
    values.next()?.ok()?;
    let (_, rest) = data.split_at_checked(values.byte_offset())?;
    Some(data.len() - rest.trim_ascii_start().len())
}

/// The oid written in `raw`, a stored object, whether or not the rest can be decoded.
pub(crate) fn oid_written_in(raw: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Named {
        oid: String,
    }
    if looks_like_cbor(raw) {
        return cbor_text(raw, "oid").map(str::to_owned);
    }
    serde_json::from_slice(raw)
        .ok()
        .map(|named: Named| named.oid)
}

/// An object in a pack.
pub(crate) struct Record {
    offset: u64,
    length: u64,
    /// The oid that its content has, if it can be decoded.
    oid: Option<String>,
    /// Whether that is also written in it, so that it is certainly not damaged.
    pub(crate) intact: bool,
    /// What an index calls it: the oid it was stored as, or the last part if that looks like a path.
    pub(crate) name: Option<String>,
}

impl Record {
    fn new(raw: &[u8], offset: usize) -> Self {
        let (oid, intact) = oid_in(raw).unzip();
        let name = oid_written_in(raw).or_else(|| oid.clone());
        Self {
            offset: offset as u64,
            length: raw.len() as u64,
            oid,
            intact: intact.unwrap_or_default(),
            name: name.and_then(|name| name.rsplit('/').next().map(str::to_owned)),
        }
    }

    /// Where it starts and ends.
    pub(crate) fn place(&self) -> (u64, u64) {
        (self.offset, self.offset + self.length)
    }

    /// Its bytes in the pack `data`.
    pub(crate) fn raw<'d>(&self, data: &'d [u8]) -> &'d [u8] {
        &data[self.offset as usize..(self.offset + self.length) as usize]
    }
}

/// The objects in a pack, up to the first bytes that are none, and where that is.
pub(crate) fn records(data: &[u8]) -> (Vec<Record>, usize) {
    let (mut out, mut at) = (Vec::new(), 0);
    while let Some(length) = object_len(&data[at..]) {
        out.push(Record::new(&data[at..at + length], at));
        at += length;
    }
    (out, at)
}

/// What the index `text` calls each of `records`, the objects in `data`, from the first on as long
/// as it has the entries of them, and what follows these in it.
fn agreeing<'t>(text: &'t str, records: &[Record], data: &[u8]) -> (Vec<&'t str>, &'t str) {
    let mut rest = text;
    let mut names = Vec::new();
    for r in records {
        let Some(written) = &r.name else { break };
        let place = format!(" {} {}\n", r.offset, r.length);
        let after = rest.strip_prefix(written.as_str());
        let name = match after.is_some_and(|after| after.starts_with(&place)) {
            true => written.len(),
            false => {
                let is_name = |end: &usize| is_alias(&rest[..*end], written, r.raw(data));
                let mut ends = places(rest, &place, written).into_iter().flatten();
                match ends.find(is_name) {
                    Some(end) => end,
                    None => break,
                }
            }
        };
        names.push(&rest[..name]);
        rest = &rest[name + place.len()..];
    }
    (names, rest)
}

/// Where in `rest`, which starts with a name for `written`, that name may end and `place` follow.
/// A name can have text like `place` in it. It has as many lines as `written`, so there is one place
/// to look; the other one is for a name that has fewer.
fn places(rest: &str, place: &str, written: &str) -> [Option<usize>; 2] {
    let lines = written.matches('\n').count();
    let after = rest.match_indices('\n').nth(lines).map(|(at, _)| at + 1);
    let end = after.and_then(|after| rest[..after].strip_suffix(place));
    [end.map(str::len), rest.find(place)]
}

/// Whether the record `raw`, in which `written` is written, can have been in a file called `name`:
/// a file system that takes both for the same keeps the name that was there first.
fn is_alias(name: &str, written: &str, raw: &[u8]) -> bool {
    // There can be more to other letters than their case.
    let same = folded(name) == folded(written) || !name.is_ascii() && !written.is_ascii();
    same && name.contains('\n') <= written.contains('\n')
        && match is_oid(written) {
            true => !matches!(condition(written, raw), Condition::Damaged(_)),
            false => matches!(condition(name, raw), Condition::Foreign(_)),
        }
}

/// What an index that is not sound comes to.
#[derive(Default)]
pub(crate) struct Sorted {
    /// The objects that are in the pack, and where.
    pub(crate) found: Vec<(String, u64, u64)>,
    /// Those that may be or have been in it, with where to look if there is something to see. It
    /// counts only if it is confirmed; see [`ObjectStore::read_doubtful`].
    pub(crate) doubtful: Vec<(String, Option<(u64, u64)>)>,
    /// Whether the index still fits the pack, so that only names in it are not sound.
    pub(crate) fits: bool,
}

/// Read an index that is not sound along with its pack, `data`.
///
/// What the pack contains, and where, is told by the pack alone. The index is asked about
/// objects that may be damaged, what else there should be, and whether the pack is still what it
/// was: as long as the two agree, or if every object in it is intact, it is. After that an object
/// that needs a signature may not be what was packed there.
pub(crate) fn sort_out(text: &str, data: &[u8]) -> Sorted {
    let (records, end) = records(data);
    let complete = end == data.len();
    let (names, rest) = agreeing(text, &records, data);
    let agreed = names.len();
    let same = complete && agreed == records.len() && rest.is_empty();
    let whole = same || complete && records.iter().all(|r| r.intact);
    let lines: Vec<Line> = text.split('\n').filter_map(Line::parse).collect();
    let named: HashSet<(&str, u64, u64)> =
        lines.iter().map(|l| (l.name, l.offset, l.length)).collect();
    let mut sorted = Sorted::default();
    for (n, r) in records.iter().enumerate() {
        // An index that was cut short does not name all.
        let known = |oid: &&str| r.intact || named.contains(&(*oid, r.offset, r.length));
        if let Some(oid) = r.oid.as_deref().filter(|oid| is_oid(oid)).filter(known) {
            if whole || n < agreed || !needs_signature(oid) {
                sorted.found.push((oid.to_owned(), r.offset, r.length));
            } else {
                let place = Some((r.offset, r.length));
                sorted.doubtful.push((oid.to_owned(), place));
            }
        }
    }
    if same {
        sorted.fits = true;
        let found: HashSet<String> = sorted.found.iter().map(|(oid, ..)| oid.clone()).collect();
        for (r, name) in records.iter().zip(names) {
            // The index names nothing else, whatever a name in it looks like.
            let mut names = r.name.as_deref().into_iter().chain([name]);
            let name = names.find(|name| is_oid(name));
            let Some(name) = name.filter(|name| !found.contains(*name)) else {
                continue;
            };
            let raw = r.raw(data);
            // What was stored like this is there. Reading it tells what it is.
            if matches!(condition(name, raw), Condition::Damaged(_)) {
                sorted.doubtful.push((name.to_owned(), None));
            } else {
                sorted.found.push((name.to_owned(), r.offset, r.length));
            }
        }
        return sorted;
    }
    let found: HashSet<&str> = sorted.found.iter().map(|(oid, ..)| oid.as_str()).collect();
    let missing = |name: &&str| is_oid(name) && !found.contains(name);
    let lines = lines.iter().filter(|line| missing(&line.name));
    sorted.doubtful.extend(lines.map(|line| {
        let unknown = !complete && line.offset >= end as u64;
        let place = unknown.then_some((line.offset, line.length));
        (line.name.to_owned(), place)
    }));
    sorted
}

/// Where the objects of a pack are.
type Locs = Vec<(String, Loc)>;

/// What an index that is not sound leaves open.
struct Unsound {
    /// Objects that may be in the pack, and where to look if that is known.
    doubtful: Vec<(String, Option<Loc>)>,
    /// See [`Sorted::fits`].
    fits: bool,
}

impl ObjectStore {
    /// Run `f` over an up-to-date index. The directory is looked at each time because another
    /// process may pack — and delete the loose copies — while this store is open. It is listed
    /// again unless it is sure that it did not change; see [`Stamp`]. An index file never changes
    /// once written, so its name is enough to tell.
    fn with_packs<T>(&self, f: impl FnOnce(&PackIndex) -> T) -> Result<T, StoreError> {
        // Before the files are listed: what changes in between is then seen the next time.
        let stamp = Stamp::of(&self.root.join("packs"));
        let cached = || self.packs.lock().unwrap_or_else(PoisonError::into_inner);
        if stamp.is_some()
            && let Some(index) = cached().as_ref().filter(|c| c.stamp == stamp)
        {
            return Ok(f(index));
        }
        // Oldest first, so that the newest copy of an oid wins below. Where another one is better,
        // `compare_copies` puts that in its place.
        let files = self.index_files()?;
        let mut cache: MutexGuard<'_, Option<PackIndex>> = cached();
        if let Some(index) = cache.as_mut().filter(|c| c.files == files) {
            index.stamp = stamp;
            return Ok(f(index));
        }
        let mut index = PackIndex {
            stamp,
            ..PackIndex::default()
        };
        for name in &files {
            let (locs, unsound) = self.read_index(name)?;
            for (oid, loc) in locs {
                let signed = needs_roots(&oid) || is_record(&oid);
                match index.locs.entry(oid) {
                    Entry::Vacant(entry) => _ = entry.insert(loc),
                    Entry::Occupied(mut entry) => {
                        let old = entry.insert(loc);
                        if signed {
                            index
                                .older
                                .entry(entry.key().clone())
                                .or_default()
                                .push(old);
                        }
                    }
                }
            }
            if let Some(Unsound { doubtful, fits }) = unsound {
                match fits {
                    true => index.foreign.push(name.clone()),
                    false => index.damaged.push(name.clone()),
                }
                for (oid, loc) in doubtful {
                    index.doubtful.entry(oid).or_default().splice(0..0, loc);
                }
            }
        }
        index.files = files;
        Ok(f(cache.insert(index)))
    }

    /// The names of the index files, oldest first: pack-10 is after pack-9.
    pub(crate) fn index_files(&self) -> Result<Vec<String>, StoreError> {
        #[cfg(test)]
        tests::LISTED.set(tests::LISTED.get() + 1);
        let mut files = names(&self.root.join("packs"), false)?;
        files.retain(|n| n.ends_with(".idx"));
        files.sort_by_key(|n| (n.len(), n.clone()));
        Ok(files)
    }

    /// The index files of the packs before the one with this number.
    fn index_files_before(&self, number: u64) -> Result<Vec<String>, StoreError> {
        let mut files = self.index_files()?;
        files.retain(|n| pack_number(n).is_some_and(|n| n < number));
        Ok(files)
    }

    /// What the pack with this index file contains, and where. If the index is not sound,
    /// also what else may have been there; see [`PackIndex::doubtful`].
    ///
    /// Such an index is not an error, or one bad line would keep the whole store from being read.
    /// [`fsck`](Self::fsck) reports it.
    fn read_index(&self, name: &str) -> Result<(Locs, Option<Unsound>), StoreError> {
        let path = self.root.join("packs").join(name);
        let file = path.with_extension("pack");
        let text = read_text(&path)?;
        let loc = |offset, length| Loc {
            file: file.clone(),
            offset,
            length,
        };
        // Without the pack, all that the index names may be gone, which is no error but damage.
        if let Some(lines) = sound_lines(&text, Some(size_of(&file)?)) {
            let lines = lines.into_iter();
            let locs = lines.map(|l| (l.name.to_owned(), loc(l.offset, l.length)));
            return Ok((locs.collect(), None));
        }
        let data = read_opt(&file)?.unwrap_or_default();
        let Sorted {
            found,
            doubtful,
            fits,
        } = sort_out(&text, &data);
        let found = found.into_iter().map(|(oid, at, len)| (oid, loc(at, len)));
        let doubtful = doubtful
            .into_iter()
            .map(|(oid, place)| (oid, place.map(|(at, len)| loc(at, len))));
        let doubtful = doubtful.collect();
        Ok((found.collect(), Some(Unsound { doubtful, fits })))
    }

    /// The index files that do not fit their pack.
    pub(crate) fn damaged_indexes(&self) -> Result<Vec<String>, StoreError> {
        self.with_packs(|index| index.damaged.clone())
    }

    /// The index files that fit their pack but name something that is not an object.
    pub(crate) fn foreign_indexes(&self) -> Result<Vec<String>, StoreError> {
        self.with_packs(|index| index.foreign.clone())
    }

    pub(crate) fn is_packed(&self, oid: &str) -> Result<bool, StoreError> {
        self.with_packs(|index| index.contains(oid))
    }

    /// Those of `oids` that are in a pack.
    pub(crate) fn packed_among(&self, mut oids: Vec<String>) -> Result<Vec<String>, StoreError> {
        if !oids.is_empty() {
            self.with_packs(|index| oids.retain(|oid| index.contains(oid)))?;
        }
        Ok(oids)
    }

    pub(crate) fn packed_oids(&self) -> Result<Vec<String>, StoreError> {
        self.with_packs(|index| {
            let doubtful = index.doubtful.keys();
            let doubtful = doubtful.filter(|oid| !index.locs.contains_key(*oid));
            index.locs.keys().chain(doubtful).cloned().collect()
        })
    }

    /// The objects that may have a signature and of which the packs may have several copies.
    pub(crate) fn packed_repeatedly(&self) -> Result<BTreeSet<String>, StoreError> {
        self.with_packs(|index| {
            let doubtful = index.doubtful.keys().filter(|oid| needs_signature(oid));
            index.older.keys().chain(doubtful).cloned().collect()
        })
    }

    /// Every copy of `oid` that a pack has, and whether there may have been another one that is
    /// damaged or not confirmed. What was never a copy of it counts as neither; see
    /// [`is_lost`](Self::is_lost).
    pub(crate) fn packed_copies(
        &self,
        judge: &Judge,
        oid: &str,
    ) -> Result<(Vec<Vec<u8>>, bool), StoreError> {
        let (locs, doubtful) = self.with_packs(|index| {
            let older = index.older.get(oid).into_iter().flatten();
            let locs: Vec<Loc> = older.chain(index.locs.get(oid)).cloned().collect();
            (locs, index.doubtful.get(oid).cloned())
        })?;
        let mut lost = doubtful.is_some();
        let mut copies = self.confirmed_among(judge, oid, &doubtful.unwrap_or_default())?;
        for loc in locs {
            match loc.read(oid) {
                Ok(raw) if is_copy(oid, &raw) => copies.push(raw),
                Ok(raw) => lost |= self.is_lost(oid, &raw),
                Err(StoreError::Corrupt { .. }) => lost = true,
                Err(e) => return Err(e),
            }
        }
        Ok((copies, lost))
    }

    /// Where the packs have or may have something stored as `oid`, the best place to look last.
    pub(crate) fn packed_places(&self, oid: &str) -> Result<Vec<Loc>, StoreError> {
        self.with_packs(|index| {
            let all = [index.doubtful.get(oid), index.older.get(oid)];
            let all = all.into_iter().flatten().flatten();
            all.chain(index.locs.get(oid)).cloned().collect()
        })
    }

    /// What the packs have stored as `oid`, whatever it is. It counts only as far as it is checked.
    pub(crate) fn packed_bytes(&self, oid: &str) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut found = Vec::new();
        for loc in self.packed_places(oid)? {
            match loc.read(oid) {
                Err(StoreError::Corrupt { .. }) => {}
                raw => found.push(raw?),
            }
        }
        Ok(found)
    }

    pub(crate) fn read_packed(&self, oid: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let (loc, doubtful) = self.with_packs(|index| {
            let doubtful = index.doubtful.get(oid).cloned();
            (index.locs.get(oid).cloned(), doubtful)
        })?;
        match (loc, doubtful) {
            (Some(loc), _) => loc.read(oid).map(Some),
            (None, Some(places)) => self.read_doubtful(oid, &places).map(Some),
            (None, None) => Ok(None),
        }
    }

    /// Read an object from a pack that may be damaged along with its index. What is at one of `places`
    /// counts only if it hashes to the oid and, where a signature is what makes an object count,
    /// if that is confirmed. Without the root keys none is.
    ///
    /// Otherwise this is an error and not `None`: the object may have been a revocation.
    fn read_doubtful(&self, oid: &str, places: &[Loc]) -> Result<Vec<u8>, StoreError> {
        let judge = Judge::new(self);
        let mut best: Option<Vec<u8>> = None;
        for raw in self.confirmed_among(&judge, oid, places)? {
            if match &best {
                Some(best) => judge.prefers(oid, &raw, best)?,
                None => true,
            } {
                best = Some(raw);
            }
        }
        best.ok_or_else(|| StoreError::Corrupt {
            oid: oid.to_owned(),
            reason: "the pack or its index is damaged".into(),
        })
    }

    /// The copies of `oid` at `places` that count, as [`read_doubtful`](Self::read_doubtful) says.
    fn confirmed_among(
        &self,
        judge: &Judge,
        oid: &str,
        places: &[Loc],
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        let mut copies = Vec::new();
        for loc in places {
            let raw = match loc.read(oid) {
                Err(StoreError::Corrupt { .. }) => continue,
                raw => raw?,
            };
            if oid_in(&raw).is_some_and(|(of, _)| of == oid)
                && (!needs_signature(oid) || judge.confirms(oid, &decode_object(&raw, oid)?)?)
            {
                copies.push(raw);
            }
        }
        Ok(copies)
    }

    /// The packed copy of `oid` to compare another one with. One that cannot be read is no better
    /// than any.
    pub(crate) fn packed_copy(&self, oid: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self.read_packed(oid) {
            Err(StoreError::Corrupt { .. }) => Ok(None),
            copy => copy,
        }
    }

    /// Fold every loose non-blob object into a new packfile; returns how many. Blobs stay
    /// loose so that redaction can always overwrite their bytes in place.
    ///
    /// A damaged object stays loose, where it is replaced when it is stored again.
    ///
    /// Give the store its root keys first, by [`with_roots`](Self::with_roots). Without them, a
    /// membership or an object that a member signs stays loose if a pack holds another copy of it, because nobody
    /// can tell which of the two is the better one.
    ///
    /// Like [`remove_leftovers`](Self::remove_leftovers), it first finishes what a pack that was
    /// killed had begun.
    ///
    /// All of it is in memory at once. Where there may be much, use
    /// [`pack_up_to`](Self::pack_up_to).
    pub fn pack(&self) -> Result<usize, StoreError> {
        self.pack_at(|_| ())
    }

    /// Like [`pack`](Self::pack), but stop before the new pack gets larger than `most`. Call it again
    /// as long as [`Packed::more`] says so, but not without end, and with a pause in between:
    ///
    /// ```no_run
    /// # fn pack(store: &avcs_store::ObjectStore) -> Result<(), avcs_store::StoreError> {
    /// let most = avcs_store::PackLimit {
    ///     bytes: 64 << 20,
    ///     objects: 1_000,
    /// };
    /// // What is left after so many calls waits for the next time.
    /// for _ in 0..1_000 {
    ///     if !store.pack_up_to(most)?.more {
    ///         break;
    ///     }
    ///     std::thread::sleep(std::time::Duration::from_millis(300));
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Whoever stores a membership or a redaction, or replaces a copy, waits while this packs, and
    /// gives up after ten seconds. The pause is for them. `more` stays true for as long as the
    /// lock keeps getting lost, hence the end.
    ///
    /// Every call packs at least one object if there is any, however large, so this goes on whatever
    /// the limit. It takes about as much memory as `most.bytes` or the largest object, whichever is
    /// more, and what the indexes of all packs take. Damaged objects, which stay loose, do not count
    /// but are read each time.
    ///
    /// Each call is complete by itself: it can be the last one, others may read and write in
    /// between, and if it is killed, the next one goes on. Every call makes a pack, and all of their
    /// indexes are read whenever a store is opened, so do not choose small numbers.
    pub fn pack_up_to(&self, most: PackLimit) -> Result<Packed, StoreError> {
        self.pack_some(most, |_| ())
    }

    /// [`pack`](Self::pack), calling `at` on the way.
    fn pack_at(&self, at: impl FnMut(Step)) -> Result<usize, StoreError> {
        Ok(self.pack_some(PackLimit::NONE, at)?.packed)
    }

    /// [`pack_up_to`](Self::pack_up_to), calling `at` on the way.
    fn pack_some(&self, most: PackLimit, mut at: impl FnMut(Step)) -> Result<Packed, StoreError> {
        let lock = self.lock_copies()?;
        at(Step::Locked);
        // What an earlier pack moved aside and did not get to decide about goes into this one.
        if !self.asides()?.is_empty() && !self.settle_asides(&lock, &mut Settled::default())? {
            return Ok(Packed::AGAIN);
        }
        let mut oids = self.loose_oids()?;
        oids.retain(|o| !has_type(o, "blob"));
        oids.sort();
        if oids.is_empty() {
            return Ok(Packed::NOTHING);
        }
        // The number is taken before anything is read, so that a later pack always holds what
        // was read later, even if this one loses its lock on the way.
        let (number, base) = self.reserve_pack()?;
        // This pack is going to win over the earlier ones, so it must not take in a copy that is
        // worse than theirs. One that is put in place from here on is not in `oids`.
        // Without the lock that cannot be told, and the copies wait for the next pack.
        if !self.uncover(&lock, &oids)? {
            return Ok(Packed::AGAIN);
        }
        let earlier = self.index_files_before(number)?;
        at(Step::Reading);
        let (mut data, mut index) = (Vec::new(), String::new());
        let mut left_out = Vec::new();
        // The memberships do not change while the lock is held.
        let judge = Judge::new(self);
        // Whether this pack has a copy that is better than a packed one.
        let mut better = false;
        let mut known = Known::default();
        let mut packed = Vec::new();
        let mut more = false;
        for oid in &oids {
            let raw = self.read_raw(oid)?;
            // Where it is, it can be replaced; a pack does not change any more.
            if matches!(condition(oid, &raw), Condition::Damaged(_)) {
                continue;
            }
            // So can a record that is not right. It would hide a right copy in an earlier pack.
            if is_record(oid) && !self.is_right(oid, &raw, &mut known)? {
                continue;
            }
            // The next pack begins with this one.
            let is_full =
                packed.len() >= most.objects || raw.len() > most.bytes.saturating_sub(data.len());
            if !packed.is_empty() && is_full {
                more = true;
                break;
            }
            // What is packed last wins, so only a better copy may follow another. A writer that
            // was suspended may have put a worse one in place just now. Without root keys nobody
            // can tell.
            if needs_roots(oid)
                && let Some(there) = self.packed_copy(oid)?
                && there != raw
            {
                if self.roots.is_empty() || !judge.prefers(oid, &raw, &there)? {
                    left_out.push(oid.clone());
                    continue;
                }
                better = true;
            }
            if data.is_empty() && most.bytes < usize::MAX {
                // Growing step by step would take up to three times as much. What is not used takes
                // none, and without this it only takes more.
                _ = data.try_reserve_exact(most.bytes.max(raw.len()));
            }
            index.push_str(&format!("{oid} {} {}\n", data.len(), raw.len()));
            let start = data.len();
            data.extend(raw);
            packed.push((oid, start..data.len()));
        }
        if !self.roots.is_empty() && !left_out.is_empty() {
            // If the lock is lost, the next pack does it, or `remove_leftovers`.
            self.uncover(&lock, &left_out)?;
        }
        // Without it, what is said to be better may not be any more. The next pack looks again.
        if better && !lock.is_held() {
            packed.clear();
            more = true;
        }
        at(Step::Read);
        if packed.is_empty() {
            // Nobody else writes to it, and it counts for nothing.
            remove(&base.with_extension("pack"))?;
            return Ok(Packed { packed: 0, more });
        }
        let count = packed.len();
        // Both files land before any loose copy goes: a crash leaves duplicates, never a loss.
        self.disk
            .write_atomic(&base.with_extension("pack"), &data)?;
        self.disk
            .write_atomic(&base.with_extension("idx"), index.as_bytes())?;
        at(Step::Written);
        // The lock may have been lost before this pack came to count, or an earlier one that had
        // lost it came to count only after this one was read. So let the copies that this one hides
        // be compared with it again.
        let mut unsettled = Vec::new();
        let late = || Ok::<_, StoreError>(self.index_files_before(number)? != earlier);
        if !self.roots.is_empty() && (!lock.is_held() || late()?) {
            let ours = |oid: &str| {
                let at = packed.binary_search_by(|(o, _)| o.as_str().cmp(oid)).ok()?;
                Some((packed[at].0, &data[packed[at].1.clone()]))
            };
            for name in self.index_files_before(number)? {
                for (oid, loc) in self.read_index(&name)?.0 {
                    let Some((oid, new)) = ours(&oid).filter(|(oid, _)| needs_roots(oid)) else {
                        continue;
                    };
                    let copy = match loc.read(oid) {
                        // It cannot be the better one.
                        Err(StoreError::Corrupt { .. }) => continue,
                        copy => copy?,
                    };
                    if copy != new {
                        let path = self.path_for(oid)?;
                        let aside = aside_path(&path, random());
                        self.disk.stage(&path, &copy)?.publish_as(&aside)?;
                        unsettled.push((oid, aside));
                    }
                }
            }
        }
        for (oid, range) in packed {
            // Without the lock, a copy could change between comparing and removing it. The ones
            // left behind go with the next pack.
            if !lock.is_held() {
                more = true;
                break;
            }
            let path = self.loose_path(oid)?;
            // Only what is in the pack may go. Anything else stays and shadows it.
            let is_packed = |copy: &Vec<u8>| *copy == data[range.clone()];
            if !read_opt(&path)?.is_some_and(|loose| is_packed(&loose)) {
                continue;
            }
            // The lock may be lost right now, and a better copy come. So take whatever is there
            // out of the way in one step, and look at it before it is gone for good.
            at(Step::Moving);
            let aside = aside_path(&path, number);
            match fs::rename(&path, &aside) {
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                moved => moved.at(&path)?,
            }
            at(Step::Moved);
            // If the lock was lost, a later pack may hold another copy, which has to be compared.
            let settled = !needs_roots(oid) || self.still_holds(&lock);
            if read_opt(&aside)?.is_none_or(|copy| is_packed(&copy) && settled) {
                remove(&aside)?;
                continue;
            }
            // Back at once if that is possible. Which copy stays is decided below.
            let _ = fs::hard_link(&aside, &path);
            unsettled.push((oid, aside));
            more = true;
            break;
        }
        // Somebody else has the lock now, or is done with it.
        drop(lock);
        for (oid, aside) in unsettled {
            self.settle_aside(oid, &aside)?;
        }
        Ok(Packed {
            packed: count,
            more,
        })
    }

    /// Create the next `.pack` file, empty, and return its number and its path without the
    /// extension. A pack counts only once it has an index, so one that is never finished does no
    /// harm; [`remove_leftovers`](Self::remove_leftovers) sets it aside.
    pub(crate) fn reserve_pack(&self) -> Result<(u64, PathBuf), StoreError> {
        let dir = self.root.join("packs");
        mkdir(&dir)?;
        let next = |f: &String| pack_number(f)?.checked_add(1);
        let mut n = names(&dir, false)?.iter().filter_map(next).max();
        loop {
            let base = dir.join(format!("pack-{}", n.unwrap_or(0)));
            let path = base.with_extension("pack");
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok((n.unwrap_or(0), base)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => n = Some(n.unwrap_or(0) + 1),
                Err(e) => return Err(e).at(path),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::thread;
    use std::time::Duration;

    use avcs_core::identity::{Keypair, PublicKey, generate_keypair, sign_message};
    use avcs_core::{Value, compute_oid};

    use super::*;
    use crate::fsio::{EXCHANGE, Exchange, MISSED};
    use crate::leftovers::step;
    use crate::lock::LockOptions;
    use crate::membership::Admins;
    use crate::store::{Moment, Prepared, decode_object};

    thread_local! {
        /// How often this thread listed the packs of a store.
        pub(super) static LISTED: Cell<u32> = const { Cell::new(0) };
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("avcs-rs-pack-{name}-{}", std::process::id());
            Self(std::env::temp_dir().join(name))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &Path, root: &Keypair) -> ObjectStore {
        let root = PublicKey::from_pem(&root.public_key).unwrap();
        let mut store = ObjectStore::new(dir).with_roots([root]);
        store.copies = LockOptions {
            max_wait: Duration::from_secs(20),
            stale: Duration::from_secs(2),
            heartbeat: Some(Duration::from_millis(100)),
        };
        store.init().unwrap();
        store
    }

    /// A store that does not refresh its lock, so that a test can take it away in peace.
    fn open_quiet(dir: &Path, root: &Keypair) -> ObjectStore {
        let mut store = open(dir, root);
        store.copies.heartbeat = None;
        store
    }

    impl ObjectStore {
        /// [`pack`](ObjectStore::pack), stepping in once the loose copies were read and once the
        /// pack is complete.
        fn pack_then(
            &self,
            read: impl FnOnce(),
            written: impl FnOnce(),
        ) -> Result<usize, StoreError> {
            let (mut read, mut written) = (Some(read), Some(written));
            self.pack_at(|step| match step {
                Step::Read => read.take().unwrap()(),
                Step::Written => written.take().unwrap()(),
                Step::Locked | Step::Reading | Step::Moving | Step::Moved => {}
            })
        }
    }

    /// How many files are gone after cleaning up, with nothing left to do.
    fn removed(store: &ObjectStore, older_than: Duration) -> usize {
        let done = store.remove_leftovers(older_than).unwrap();
        assert_eq!((done.again_in, done.undecided), (None, 0));
        done.removed
    }

    fn stored_bytes(v: &Value) -> Vec<u8> {
        avcs_core::encode_cbor(&ObjectStore::prepare(v).unwrap().value).unwrap()
    }

    fn lose_lock(store: &ObjectStore) {
        fs::remove_dir_all(store.root().join("locks/pack.lock")).unwrap();
    }

    fn copies(root: &Keypair) -> (Value, Value) {
        copies_for("a", root)
    }

    /// A membership of `actor` without a signature, and the same one signed by `root`.
    fn copies_for(actor: &str, root: &Keypair) -> (Value, Value) {
        let json = format!(
            r#"{{"type":"membership","actorId":"{actor}","publicKey":"k","revokedAt":"t"}}"#
        );
        let plain = Value::from_json(&json).unwrap();
        let signed = sign(plain.clone(), root);
        (plain, signed)
    }

    fn sign(mut v: Value, key: &Keypair) -> Value {
        let kind = v.str_field("type").unwrap().to_owned();
        if let Value::Obj(m) = &mut v {
            let oid = compute_oid(&kind, m).unwrap();
            let sig = sign_message(&key.private_key, &oid).unwrap();
            let sig = Value::from_json(&format!(r#"{{"sig":"{sig}"}}"#)).unwrap();
            m.insert("sig".into(), sig);
        }
        v
    }

    #[test]
    fn a_copy_that_is_not_in_the_pack_is_kept() {
        let (dir, root) = (Scratch::new("kept"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let oid = a.put(&plain).unwrap();
        let packed = a.pack_then(
            || (),
            || {
                lose_lock(&a);
                b.put(&signed).unwrap();
            },
        );
        assert_eq!(packed.unwrap(), 1);
        for store in [&a, &b] {
            assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
        a.pack().unwrap();
        assert_eq!(a.get(&oid).unwrap().get("sig"), signed.get("sig"));
        assert!(!a.path_for(&oid).unwrap().exists());
    }

    #[test]
    fn a_pack_that_was_overtaken_does_not_hide_the_later_one() {
        let (dir, root) = (Scratch::new("overtaken"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let oid = a.put(&plain).unwrap();
        let overtake = || {
            lose_lock(&a);
            b.put(&signed).unwrap();
            assert_eq!(b.pack().unwrap(), 1);
        };
        a.pack_then(overtake, || ()).unwrap();
        assert!(!a.path_for(&oid).unwrap().exists());
        for store in [&a, &b, &open(&dir.0, &root)] {
            assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
    }

    /// One object at a time.
    const ONE: PackLimit = PackLimit {
        bytes: usize::MAX,
        objects: 1,
    };

    #[test]
    fn packing_in_parts_goes_on_after_the_lock_was_lost() {
        for when in [Step::Read, Step::Written, Step::Moving, Step::Moved] {
            let root = generate_keypair().unwrap();
            let dir = Scratch::new(&format!("parts-{when:?}"));
            let store = open_quiet(&dir.0, &root);
            let oids: Vec<_> = (0..4).map(|n| store.put(&operation(n)).unwrap()).collect();
            let mut lost = false;
            let done = store.pack_some(ONE, |step| {
                if step == when && !lost {
                    lost = true;
                    lose_lock(&store);
                }
            });
            assert!(done.unwrap().more, "{when:?}");
            let mut calls = 0;
            while store.pack_up_to(ONE).unwrap().more {
                calls += 1;
                assert!(calls < 10, "{when:?}");
            }
            assert!(store.loose_oids().unwrap().is_empty(), "{when:?}");
            for oid in &oids {
                assert!(store.get(oid).is_ok(), "{when:?}");
            }
        }
    }

    #[test]
    fn a_pack_that_lost_its_lock_says_to_call_again() {
        // With a copy that was left aside before, and one after the other as it goes on.
        for (left_aside, when) in [
            (true, Step::Locked),
            (false, Step::Locked),
            (false, Step::Reading),
            (false, Step::Written),
            (false, Step::Moving),
        ] {
            let case = format!("{when:?}-{left_aside}");
            let (dir, root) = (Scratch::new(&case), generate_keypair().unwrap());
            let store = open_quiet(&dir.0, &root);
            let (plain, signed) = copies(&root);
            // Before anything is read, the packed copy is the better one, and then the loose one.
            let (packed, loose) = match when {
                Step::Locked => (&signed, &plain),
                _ => (&plain, &signed),
            };
            let oid = store.put(packed).unwrap();
            assert_eq!(store.pack().unwrap(), 1);
            leave(&store, loose);
            let path = store.path_for(&oid).unwrap();
            if left_aside {
                fs::copy(&path, aside_path(&path, 7)).unwrap();
            }
            let mut lost = false;
            // All of it fits, so only the lock is a reason to go on.
            let done = store.pack_some(PackLimit::NONE, |step| {
                if step == when {
                    lost = true;
                    lose_lock(&store);
                }
            });
            assert!(done.unwrap().more && lost, "{case}");
            let mut calls = 0;
            while store.pack_up_to(PackLimit::NONE).unwrap().more {
                calls += 1;
                assert!(calls < 3, "{case}");
            }
            assert!(
                !path.exists() && store.asides().unwrap().is_empty(),
                "{case}"
            );
            assert_eq!(
                store.get(&oid).unwrap().get("sig"),
                signed.get("sig"),
                "{case}"
            );
        }
    }

    #[test]
    fn a_pack_without_its_lock_removes_nothing() {
        let (dir, root) = (Scratch::new("lost"), generate_keypair().unwrap());
        let store = open_quiet(&dir.0, &root);
        let oid = store.put(&copies(&root).0).unwrap();
        let taken = || fs::write(store.root().join("locks/pack.lock/owner"), "1:1000").unwrap();
        store.pack_then(|| (), taken).unwrap();
        assert!(store.path_for(&oid).unwrap().exists());
        assert!(store.is_packed(&oid).unwrap());
        // The lock belongs to somebody else now, who is long gone.
        store.pack().unwrap();
        assert!(!store.path_for(&oid).unwrap().exists());
    }

    #[test]
    fn an_unfinished_pack_is_passed_over() {
        let (dir, root) = (Scratch::new("unfinished"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let oid = store.put(&copies(&root).0).unwrap();
        fs::create_dir_all(store.root().join("packs")).unwrap();
        fs::write(store.root().join("packs/pack-4.pack"), "").unwrap();
        store.pack().unwrap();
        assert!(store.root().join("packs/pack-5.idx").exists());
        assert!(store.get(&oid).is_ok());
    }

    #[test]
    fn copies_are_chosen_again_after_losing_the_lock() {
        let (dir, root) = (Scratch::new("again"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let p = ObjectStore::prepare(&plain).unwrap();
        let mut rounds = 0;
        let put = a.put_prepared(std::slice::from_ref(&p), |m| {
            if m != Moment::Renewed {
                return;
            }
            rounds += 1;
            if rounds == 1 {
                lose_lock(&a);
                b.put(&signed).unwrap();
            }
        });
        assert!(put.unwrap()[0].existed);
        assert_eq!(rounds, 1, "nothing is left to write");
        assert_eq!(a.get(&p.oid).unwrap().get("sig"), signed.get("sig"));
        assert_eq!(a.read_obj_log().unwrap(), [p.oid]);
    }

    fn operation(n: u32) -> Value {
        Value::from_json(&format!(r#"{{"type":"operation","lamport":{n}}}"#)).unwrap()
    }

    #[test]
    fn memberships_go_in_place_last_and_each_under_the_lock() {
        // Losing the lock before the first, the second or the third of them.
        for lost_at in 1..=3 {
            let dir = Scratch::new(&format!("each-{lost_at}"));
            let root = generate_keypair().unwrap();
            let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
            let members = ["x", "y", "z"].map(|actor| copies_for(actor, &root));
            let mut chunk: Vec<Prepared> = Vec::new();
            for (n, (plain, _)) in members.iter().enumerate() {
                chunk.push(ObjectStore::prepare(plain).unwrap());
                chunk.push(ObjectStore::prepare(&operation(n as u32)).unwrap());
            }
            let oids: Vec<String> = chunk.iter().map(|p| p.oid.clone()).collect();
            let mut looks = 0;
            let mut stamps = Vec::new();
            let puts = a.put_prepared(&chunk, |m| {
                if m != Moment::Renewed {
                    return;
                }
                looks += 1;
                stamps.push(fs::read(a.root().join("locks/pack.lock/owner")).unwrap());
                for op in oids.iter().filter(|o| o.starts_with("operation")) {
                    assert!(a.has(op).unwrap());
                }
                if looks == lost_at {
                    lose_lock(&a);
                    // The last one gets a better copy.
                    b.put(&members[2].1).unwrap();
                }
            });
            // Asked again only about the ones not in place yet, and not about the last.
            assert_eq!(looks, 3);
            stamps.dedup();
            assert_eq!(stamps.len(), 3, "refreshed each time");
            let puts = puts.unwrap();
            assert_eq!(puts.iter().map(|p| p.oid.clone()).collect::<Vec<_>>(), oids);
            let existed: Vec<bool> = puts.iter().map(|p| p.existed).collect();
            assert_eq!(existed, [false, false, false, false, true, false]);
            let sig = |i: usize| a.get(&oids[i]).unwrap().get("sig").cloned();
            assert_eq!((sig(0), sig(2)), (None, None));
            assert_eq!(sig(4).as_ref(), members[2].1.get("sig"));
            // One line each, whoever wrote it.
            let log = fs::read_to_string(a.root().join("objlog")).unwrap();
            let mut logged: Vec<&str> = log.lines().collect();
            logged.sort();
            let mut all = oids.clone();
            all.sort();
            assert_eq!(logged, all);
            // Nothing half-written stays behind.
            for shard in names(&a.objects_dir(), true).unwrap() {
                for file in names(&a.objects_dir().join(shard), false).unwrap() {
                    assert!(file.ends_with(".json"), "{file}");
                }
            }
        }
    }

    #[test]
    fn what_was_written_is_logged_even_if_the_lock_is_not_to_be_had() {
        let (dir, root) = (Scratch::new("busy"), generate_keypair().unwrap());
        let (mut a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        a.copies.max_wait = Duration::from_millis(50);
        let held = b.lock_copies().unwrap();
        let (plain, _) = copies(&root);
        let chunk = [operation(1), plain];
        assert!(matches!(
            a.put_many(&chunk),
            Err(StoreError::LockTimeout(_))
        ));
        assert_eq!(a.read_op_log().unwrap().len(), 1);
        drop(held);
        let puts = a.put_many(&chunk).unwrap();
        assert_eq!((puts[0].existed, puts[1].existed), (true, false));
        assert_eq!(a.read_obj_log().unwrap().len(), 2);
    }

    fn redaction() -> Value {
        Value::from_json(r#"{"type":"redaction","blobOid":"b","reason":"r","by":"a"}"#).unwrap()
    }

    #[test]
    fn redactions_are_stored_after_the_memberships_or_not_at_all() {
        let (dir, root) = (Scratch::new("order"), generate_keypair().unwrap());
        let (mut a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        a.copies.max_wait = Duration::from_millis(50);
        let (plain, _) = copies(&root);
        // Far enough apart to be written in different chunks.
        let mut objects = vec![redaction()];
        objects.extend((0..300).map(operation));
        objects.push(plain.clone());
        let red = ObjectStore::prepare(&redaction()).unwrap().oid;

        let held = b.lock_copies().unwrap();
        let mut batch = a.batch();
        batch.put(&redaction()).unwrap();
        batch.put(&plain).unwrap();
        for stored in [a.put_many(&objects).map(drop), batch.commit().map(drop)] {
            assert!(matches!(stored, Err(StoreError::LockTimeout(_))));
            assert!(!a.has(&red).unwrap());
        }
        assert_eq!(a.read_op_log().unwrap().len(), 300);
        // A redaction has copies to choose from too, so it waits even on its own.
        let alone = a.put_many(&[redaction()]);
        assert!(matches!(alone, Err(StoreError::LockTimeout(_))));
        assert!(!a.has(&red).unwrap());
        drop(held);

        let prepared: Vec<Prepared> = [redaction(), plain]
            .iter()
            .map(|o| ObjectStore::prepare(o).unwrap())
            .collect();
        let mut looks = 0;
        let puts = a.put_prepared(&prepared, |m| {
            if m != Moment::Renewed {
                return;
            }
            looks += 1;
            assert!(!a.has(&red).unwrap());
        });
        assert_eq!(looks, 2);
        let oids: Vec<String> = puts.unwrap().into_iter().map(|p| p.oid).collect();
        assert_eq!(oids, [prepared[0].oid.clone(), prepared[1].oid.clone()]);
        assert!(a.has(&red).unwrap());
    }

    #[test]
    fn results_come_in_the_order_of_the_objects() {
        let (dir, root) = (Scratch::new("results"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let mut objects = vec![redaction(), copies(&root).0];
        objects.extend((0..200).map(operation));
        objects.extend([copies_for("b", &root).1, redaction(), operation(7)]);
        let expected: Vec<String> = objects
            .iter()
            .map(|o| ObjectStore::prepare(o).unwrap().oid)
            .collect();
        let puts = store.put_many(&objects).unwrap();
        let oids: Vec<String> = puts.iter().map(|p| p.oid.clone()).collect();
        assert_eq!(oids, expected);
        let again: Vec<usize> = (0..puts.len()).filter(|i| puts[*i].existed).collect();
        assert_eq!(again, [203, 204]);
        assert_eq!(store.read_obj_log().unwrap().len(), 203);
    }

    #[test]
    fn copies_of_a_redaction_are_chosen_again_after_losing_the_lock() {
        let (dir, root) = (Scratch::new("redaction"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let admin = generate_keypair().unwrap();
        let member = format!(
            r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{}"}}"#,
            admin.public_key.replace('\n', "\\n")
        );
        a.put(&sign(Value::from_json(&member).unwrap(), &root))
            .unwrap();
        let signed = sign(redaction(), &admin);
        let p = ObjectStore::prepare(&redaction()).unwrap();
        let mut looks = 0;
        let put = a.put_prepared(std::slice::from_ref(&p), |m| {
            if m != Moment::Renewed {
                return;
            }
            looks += 1;
            if looks == 1 {
                lose_lock(&a);
                b.put(&signed).unwrap();
            }
        });
        assert!(put.unwrap()[0].existed);
        assert_eq!(looks, 1, "nothing is left to write");
        assert_eq!(a.get(&p.oid).unwrap().get("sig"), signed.get("sig"));
    }

    #[test]
    fn a_first_copy_does_not_replace_one_that_came_after_the_last_look() {
        let (dir, root) = (Scratch::new("placing"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let objects = [plain, copies_for("z", &root).0].map(|o| ObjectStore::prepare(&o).unwrap());
        let mut looks = 0;
        let puts = a.put_prepared(&objects, |m| {
            if m != Moment::Placing {
                return;
            }
            looks += 1;
            if looks == 1 {
                lose_lock(&a);
                b.put(&signed).unwrap();
            }
        });
        let existed: Vec<bool> = puts.unwrap().iter().map(|p| p.existed).collect();
        assert_eq!(existed, [true, false]);
        assert_eq!(looks, 2, "the first is not asked about again");
        let oid = &objects[0].oid;
        assert_eq!(a.get(oid).unwrap().get("sig"), signed.get("sig"));
        assert_eq!(a.read_obj_log().unwrap().len(), 2);
        let shard = a.path_for(oid).unwrap();
        for file in names(shard.parent().unwrap(), false).unwrap() {
            assert!(file.ends_with(".json"), "{file}");
        }
    }

    #[test]
    fn a_copy_that_was_packed_after_the_last_look_is_not_shadowed() {
        // With another object to come, and as the last one.
        for more in [true, false] {
            let dir = Scratch::new(&format!("shadow-{more}"));
            let root = generate_keypair().unwrap();
            let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
            let (plain, signed) = copies(&root);
            let mut objects = vec![ObjectStore::prepare(&plain).unwrap()];
            objects.extend(more.then(|| ObjectStore::prepare(&copies_for("z", &root).0).unwrap()));
            let mut looks = 0;
            let puts = a.put_prepared(&objects, |m| {
                if m != Moment::Placing {
                    return;
                }
                looks += 1;
                if looks == 1 {
                    lose_lock(&a);
                    b.put(&signed).unwrap();
                    assert_eq!(b.pack().unwrap(), 1);
                }
            });
            assert_eq!(puts.unwrap().len(), objects.len());
            assert_eq!(looks, objects.len());
            let oid = &objects[0].oid;
            for _ in 0..2 {
                assert_eq!(a.get(oid).unwrap().get("sig"), signed.get("sig"));
                a.pack().unwrap();
                assert!(!a.path_for(oid).unwrap().exists());
            }
            assert_eq!(a.read_obj_log().unwrap().len(), objects.len());
        }
    }

    /// Put `copy` in place as a writer does that is stopped right after.
    fn leave(store: &ObjectStore, copy: &Value) -> String {
        let p = ObjectStore::prepare(copy).unwrap();
        let path = store.path_for(&p.oid).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, avcs_core::encode_cbor(&p.value).unwrap()).unwrap();
        p.oid
    }

    /// How often `f` lists the packs.
    fn listings<T>(f: impl FnOnce() -> T) -> (T, u32) {
        let before = LISTED.get();
        let done = f();
        (done, LISTED.get() - before)
    }

    /// Wait until a change of the packs of `store` is sure to show.
    #[cfg(unix)]
    fn settle(store: &ObjectStore) {
        while Stamp::of(&store.root().join("packs")).is_none() {
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_change_shows_only_after_the_longest_step() {
        let at = |modified, changed| Stamp {
            device: 1,
            inode: 1,
            modified: (modified, 999_999_999),
            changed: (changed, 0),
        };
        assert!(at(97, 97).is_settled(100));
        // Either time may be the later one, and a clock may have been set back.
        for (modified, changed) in [(98, 97), (97, 98), (100, 97), (97, 100), (500, 97)] {
            assert!(!at(modified, changed).is_settled(100));
        }
    }

    #[test]
    #[cfg(unix)]
    fn packs_are_listed_again_only_if_they_may_have_changed() {
        let (dir, root) = (Scratch::new("listed"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let get = |oid: &str| listings(|| store.get(oid));
        let start = std::time::Instant::now();
        let first = store.put(&operation(1)).unwrap();
        store.pack().unwrap();
        let listed = [&first, &first].map(|oid| get(oid).1);
        // Something else may change it at the same time.
        if start.elapsed() < Duration::from_secs(1) {
            assert_eq!(listed, [1, 1]);
        }
        settle(&store);
        assert_eq!(get(&first).1, 1);
        assert_eq!([&first, &first].map(|oid| get(oid).1), [0, 0]);
        assert_eq!(listings(|| store.has(&first).unwrap()), (true, 0));
    }

    /// Two stores in one directory with a pack, and the first knows that it did not change.
    #[cfg(unix)]
    fn settled_twice(name: &str, root: &Keypair) -> (Scratch, ObjectStore, ObjectStore) {
        let dir = Scratch::new(name);
        let (store, other) = (open(&dir.0, root), open(&dir.0, root));
        let first = other.put(&operation(1)).unwrap();
        other.pack().unwrap();
        settle(&store);
        store.get(&first).unwrap();
        assert_eq!(listings(|| store.get(&first).unwrap()).1, 0);
        (dir, store, other)
    }

    #[test]
    #[cfg(unix)]
    fn what_another_store_packs_is_found_at_once() {
        let root = generate_keypair().unwrap();
        let (_dir, store, other) = settled_twice("found", &root);
        let second = other.put(&operation(2)).unwrap();
        other.pack().unwrap();
        assert!(!store.path_for(&second).unwrap().exists());
        store.get(&second).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn a_better_copy_is_seen_while_it_moves_to_a_new_pack() {
        let root = generate_keypair().unwrap();
        let (_dir, store, other) = settled_twice("moves", &root);
        let get = |oid: &str| store.get(oid).unwrap().get("sig").cloned();
        let (plain, signed) = copies_for("a", &root);
        let oid = other.put(&plain).unwrap();
        other.pack().unwrap();
        settle(&store);
        // The one in this pack has no signature.
        assert_eq!(get(&oid), None);
        other.put(&signed).unwrap();
        assert_eq!(get(&oid).as_ref(), signed.get("sig"));
        other.pack().unwrap();
        assert!(!store.path_for(&oid).unwrap().exists());
        assert_eq!(get(&oid).as_ref(), signed.get("sig"));
    }

    #[test]
    #[cfg(unix)]
    fn what_is_gone_from_the_packs_is_missed_at_once() {
        // All of them wait at the same time.
        let cases = ["idx", "pack", "both", "all"].map(|gone| {
            thread::spawn(move || {
                let root = generate_keypair().unwrap();
                let (_dir, store, _) = settled_twice(&format!("gone-{gone}"), &root);
                let oid = ObjectStore::prepare(&operation(1)).unwrap().oid;
                let packs = store.root().join("packs");
                let index = packs.join(store.index_files().unwrap().pop().unwrap());
                let away = |file: &Path| {
                    let to = store.root().join(file.file_name().unwrap());
                    fs::rename(file, to).unwrap();
                };
                match gone {
                    "idx" => away(&index),
                    "pack" => away(&index.with_extension("pack")),
                    "both" => _ = (away(&index), away(&index.with_extension("pack"))),
                    _ => fs::rename(&packs, store.root().join("moved")).unwrap(),
                }
                let missed = store.get(&oid);
                match gone {
                    "pack" => assert!(matches!(missed, Err(StoreError::Io { .. })), "{missed:?}"),
                    _ => assert!(
                        matches!(missed, Err(StoreError::NotFound(_))),
                        "{gone}: {missed:?}"
                    ),
                }
            })
        });
        for case in cases {
            case.join().unwrap();
        }
    }

    #[test]
    fn a_pack_keeps_the_better_copy_of_an_earlier_one() {
        let (dir, root) = (Scratch::new("better"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let admin = generate_keypair().unwrap();
        let member = format!(
            r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{}"}}"#,
            admin.public_key.replace('\n', "\\n")
        );
        let member = Value::from_json(&member).unwrap();
        let signed = [sign(member.clone(), &root), sign(redaction(), &admin)];
        store.put_many(&signed).unwrap();
        assert_eq!(store.pack().unwrap(), 2);
        // Which signature on the redaction counts is only known once the membership is back.
        let other = sign(redaction(), &generate_keypair().unwrap());
        let oids = [&member, &other].map(|copy| leave(&store, copy));
        assert!(store.get(&oids[0]).unwrap().get("sig").is_none());
        // Without the lock nothing changes.
        let lock = store.lock_copies().unwrap();
        lose_lock(&store);
        assert!(!store.uncover(&lock, &oids).unwrap());
        assert!(store.get(&oids[0]).unwrap().get("sig").is_none());
        drop(lock);
        assert_eq!(store.pack().unwrap(), 2);
        for (oid, signed) in oids.iter().zip(&signed) {
            assert!(!store.path_for(oid).unwrap().exists());
            assert_eq!(store.get(oid).unwrap().get("sig"), signed.get("sig"));
        }
        // The other way round, the loose copy is the better one.
        let (plain, better) = copies_for("z", &root);
        let oid = store.put(&plain).unwrap();
        store.pack().unwrap();
        store.put(&better).unwrap();
        store.pack().unwrap();
        assert_eq!(store.get(&oid).unwrap().get("sig"), better.get("sig"));
    }

    #[test]
    fn a_copy_that_comes_right_before_the_packed_one_is_removed_stays() {
        // Stored only, or packed as well; and with yet another one after it was moved.
        for (packs, then) in [(false, false), (true, false), (false, true), (true, true)] {
            let dir = Scratch::new(&format!("moving-{packs}-{then}"));
            let root = generate_keypair().unwrap();
            let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
            let (plain, signed) = copies(&root);
            let oid = a.put(&plain).unwrap();
            let last = a.put(&operation(1)).unwrap();
            a.pack_at(|step| match step {
                Step::Moving => {
                    lose_lock(&a);
                    b.put(&signed).unwrap();
                    if packs {
                        b.pack().unwrap();
                    }
                }
                Step::Moved if then => _ = b.put(&signed).unwrap(),
                _ => {}
            })
            .unwrap();
            for _ in 0..2 {
                assert_eq!(a.get(&oid).unwrap().get("sig"), signed.get("sig"));
                assert!(a.get(&last).is_ok());
                assert_eq!(removed(&a, Duration::ZERO), 0);
                a.pack().unwrap();
            }
            assert!(a.loose_oids().unwrap().is_empty());
        }
    }

    #[test]
    fn a_pack_that_was_stopped_after_moving_a_copy_is_finished() {
        let root = generate_keypair().unwrap();
        let (plain, signed) = copies(&root);
        // What was moved is the packed copy, or a better one that came in between.
        for better in [false, true] {
            // Afterwards nothing happens, or the same object comes again and is packed.
            for later in [None, Some(&plain), Some(&signed)] {
                let dir = Scratch::new(&format!("stopped-{better}"));
                let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
                let oid = a.put(&plain).unwrap();
                let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    a.pack_at(|step| match step {
                        Step::Moving if better => {
                            lose_lock(&a);
                            b.put(&signed).unwrap();
                        }
                        Step::Moved => std::panic::resume_unwind(Box::new(())),
                        _ => {}
                    })
                }));
                assert!(stopped.is_err());
                assert!(!a.path_for(&oid).unwrap().exists());
                assert!(a.has(&oid).unwrap());
                if let Some(copy) = later {
                    b.put(copy).unwrap();
                    b.pack().unwrap();
                }
                // It does not matter how old it is.
                // The later pack has done it already.
                let left = usize::from(later.is_none());
                assert_eq!(b.asides().unwrap().len(), left);
                assert_eq!(removed(&b, Duration::MAX), left);
                assert_eq!(removed(&b, Duration::ZERO), 0);
                let expect_signed = better || later == Some(&signed);
                for _ in 0..2 {
                    let sig = a.get(&oid).unwrap().get("sig").cloned();
                    assert_eq!(sig.as_ref(), signed.get("sig").filter(|_| expect_signed));
                    a.pack().unwrap();
                }
            }
        }
    }

    #[test]
    fn a_copy_that_was_moved_aside_never_replaces_a_better_one() {
        let (dir, root) = (Scratch::new("aside"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let (plain, signed) = copies(&root);
        let raw = |v: &Value| {
            let p = ObjectStore::prepare(v).unwrap();
            avcs_core::encode_cbor(&p.value).unwrap()
        };
        let oid = store.put(&signed).unwrap();
        let path = store.path_for(&oid).unwrap();
        for packed in [false, true] {
            for left in [raw(&plain), raw(&signed), vec![0xff]] {
                fs::write(aside_path(&path, 7), left).unwrap();
                assert_eq!(removed(&store, Duration::ZERO), 1);
                assert_eq!(path.exists(), !packed);
                assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
            }
            store.pack().unwrap();
        }
        // And it is all there is, or better than what is there.
        for there in [None, Some(raw(&plain)), Some(vec![0xff])] {
            fs::remove_dir_all(store.root().join("packs")).unwrap_or_default();
            remove(&path).unwrap();
            if let Some(there) = there {
                fs::write(&path, there).unwrap();
            }
            fs::write(aside_path(&path, 7), raw(&signed)).unwrap();
            assert_eq!(removed(&store, Duration::ZERO), 1);
            assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
    }

    #[test]
    fn cleaning_up_waits_until_the_lock_of_a_killed_process_expires() {
        let (dir, root) = (Scratch::new("expires"), generate_keypair().unwrap());
        let mut store = open(&dir.0, &root);
        store.copies.max_wait = Duration::from_millis(50);
        store.copies.stale = Duration::from_secs(3);
        let (plain, signed) = copies(&root);
        let oid = store.put(&plain).unwrap();
        let path = store.path_for(&oid).unwrap();
        let aside = aside_path(&path, 7);
        fs::write(&aside, stored_bytes(&signed)).unwrap();
        let temporary = store.root().join("HEAD.tmp-1-2");
        fs::write(&temporary, "x").unwrap();
        // It was killed just now.
        std::mem::forget(store.lock("pack", &LockOptions::default()).unwrap());
        assert!(matches!(store.pack(), Err(StoreError::LockTimeout(_))));
        thread::scope(|scope| {
            let cleaning = scope.spawn(|| removed(&store, Duration::ZERO));
            // The temporary files do not wait for that.
            while temporary.exists() {
                assert!(!cleaning.is_finished());
                thread::sleep(Duration::from_millis(5));
            }
            assert!(aside.exists());
            assert_eq!(cleaning.join().unwrap(), 2);
        });
        assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
    }

    #[test]
    fn temporary_files_are_removed_even_if_the_lock_is_not_to_be_had() {
        let (dir, root) = (Scratch::new("held"), generate_keypair().unwrap());
        let mut store = open(&dir.0, &root);
        store.copies.max_wait = Duration::from_millis(50);
        store.copies.stale = Duration::from_millis(100);
        let (plain, signed) = copies(&root);
        let path = store.path_for(&store.put(&plain).unwrap()).unwrap();
        fs::write(aside_path(&path, 7), stored_bytes(&signed)).unwrap();
        let temporary = store.root().join("HEAD.tmp-1-2");
        fs::write(&temporary, "x").unwrap();
        // A lock that does not expire.
        let lock = store.root().join("locks/pack.lock");
        fs::create_dir_all(&lock).unwrap();
        fs::write(lock.join("owner"), "1:9999999999999:0").unwrap();
        let cleaned = store.remove_leftovers(Duration::ZERO);
        assert!(matches!(cleaned, Err(StoreError::LockTimeout(_))));
        assert!(!temporary.exists());
        // If there is nothing to decide, it does not take the lock.
        remove(&aside_path(&path, 7)).unwrap();
        fs::write(&temporary, "x").unwrap();
        assert_eq!(removed(&store, Duration::ZERO), 1);
    }

    #[test]
    fn a_copy_that_was_put_back_is_compared_with_the_packs_again() {
        let root = generate_keypair().unwrap();
        let (plain, signed) = copies(&root);
        // By whoever put it back, by cleaning up later, or by the next pack.
        for by in 0..3 {
            let dir = Scratch::new(&format!("put-back-{by}"));
            let store = open(&dir.0, &root);
            let oid = store.put(&signed).unwrap();
            store.pack().unwrap();
            leave(&store, &plain);
            assert!(store.get(&oid).unwrap().get("sig").is_none());
            match by {
                0 => {
                    let gone = aside_path(&store.path_for(&oid).unwrap(), 7);
                    store.settle_aside(&oid, &gone).unwrap();
                }
                1 => assert_eq!(removed(&store, Duration::ZERO), 0),
                _ => _ = store.pack().unwrap(),
            }
            assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
    }

    #[test]
    fn a_pack_takes_in_what_an_earlier_one_moved_aside() {
        let (dir, root) = (Scratch::new("takes-in"), generate_keypair().unwrap());
        let store = open(&dir.0, &root);
        let (plain, signed) = copies(&root);
        let oid = store.put(&plain).unwrap();
        store.pack().unwrap();
        // There is no other loose object.
        let path = store.path_for(&oid).unwrap();
        fs::write(aside_path(&path, 7), stored_bytes(&signed)).unwrap();
        assert_eq!(store.pack().unwrap(), 1);
        assert!(store.asides().unwrap().is_empty() && !path.exists());
        assert_eq!(store.get(&oid).unwrap().get("sig"), signed.get("sig"));
    }

    #[test]
    fn memberships_are_settled_before_the_redactions_they_decide_about() {
        let admin = generate_keypair().unwrap();
        let member = format!(
            r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{}"}}"#,
            admin.public_key.replace('\n', "\\n")
        );
        let member = Value::from_json(&member).unwrap();
        let red = sign(redaction(), &admin);
        let other = sign(redaction(), &generate_keypair().unwrap());
        // The signed membership was moved aside, or is in a pack and shadowed.
        for shadowed in [false, true] {
            let dir = Scratch::new(&format!("first-{shadowed}"));
            let root = generate_keypair().unwrap();
            let store = open(&dir.0, &root);
            let signed = sign(member.clone(), &root);
            if shadowed {
                store.put(&signed).unwrap();
                store.pack().unwrap();
            }
            let member_path = store.path_for(&leave(&store, &member)).unwrap();
            if !shadowed {
                fs::write(aside_path(&member_path, 7), stored_bytes(&signed)).unwrap();
            }
            let oid = leave(&store, &other);
            let path = store.path_for(&oid).unwrap();
            fs::write(aside_path(&path, 7), stored_bytes(&red)).unwrap();
            assert_eq!(removed(&store, Duration::ZERO), 2 - usize::from(shadowed));
            assert_eq!(store.get(&oid).unwrap().get("sig"), red.get("sig"));
        }
    }

    #[test]
    fn without_a_root_key_a_copy_that_may_be_better_is_kept() {
        let root = generate_keypair().unwrap();
        let (plain, signed) = copies(&root);
        // What is there is loose or packed, and either of the two may be the signed one.
        for (packed, aside_is_signed) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let dir = Scratch::new(&format!("rootless-{packed}-{aside_is_signed}"));
            let rooted = open(&dir.0, &root);
            let rootless = ObjectStore::new(&dir.0);
            let (there, moved) = match aside_is_signed {
                true => (&plain, &signed),
                false => (&signed, &plain),
            };
            let oid = rooted.put(there).unwrap();
            if packed {
                rooted.pack().unwrap();
            }
            let path = rooted.path_for(&oid).unwrap();
            let aside = aside_path(&path, 7);
            fs::write(&aside, stored_bytes(moved)).unwrap();
            let done = rootless.remove_leftovers(Duration::ZERO).unwrap();
            assert_eq!((done.removed, done.undecided), (0, 1));
            rootless.pack().unwrap();
            assert_eq!(rooted.asides().unwrap().len(), 1);
            assert_eq!(rootless.get(&oid).unwrap().get("sig"), there.get("sig"));
            assert_eq!(removed(&rooted, Duration::ZERO), 1);
            assert_eq!(rooted.get(&oid).unwrap().get("sig"), signed.get("sig"));
            // The same copy again is no question, and neither is the only one.
            fs::write(&aside, rooted.read_raw(&oid).unwrap()).unwrap();
            assert_eq!(removed(&rootless, Duration::ZERO), 1);
            fs::remove_dir_all(rooted.root().join("packs")).unwrap_or_default();
            remove(&path).unwrap();
            fs::write(&aside, stored_bytes(&signed)).unwrap();
            assert_eq!(removed(&rootless, Duration::ZERO), 1);
            assert_eq!(rootless.get(&oid).unwrap().get("sig"), signed.get("sig"));
        }
    }

    /// The four ways in which a copy takes the place of another, or of none.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Way {
        /// A copy that was moved aside is put back where there is none.
        BackAlone,
        /// It is put back in the place of a worse one.
        BackOver,
        /// A better copy is stored.
        Stored,
        /// The one in place is taken away for the one in a pack.
        Withdrawn,
    }
    const WAYS: [Way; 4] = [Way::BackAlone, Way::BackOver, Way::Stored, Way::Withdrawn];

    /// Objects with copies to choose from, one for each way to do so.
    const KINDS: [&str; 3] = ["membership", "redaction", "operation"];

    /// Three copies of one object, each better than the one before, what they rest on, and the
    /// root keys.
    fn ranked(kind: &str) -> ([Value; 3], Option<Value>, [PublicKey; 2]) {
        let keys = [(); 3].map(|()| generate_keypair().unwrap());
        let roots = [&keys[0], &keys[1]].map(|k| PublicKey::from_pem(&k.public_key).unwrap());
        let plain = match kind {
            "membership" => {
                let plain = copies(&keys[0]).0;
                let signed = [&keys[1], &keys[0]].map(|key| sign(plain.clone(), key));
                let [second, first] = signed;
                return ([plain, second, first], None, roots);
            }
            "redaction" => redaction(),
            _ => Value::from_json(r#"{"type":"operation","actor":{"id":"a"}}"#).unwrap(),
        };
        let admin = format!(
            r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{}"}}"#,
            keys[2].public_key.replace('\n', "\\n")
        );
        let admin = sign(Value::from_json(&admin).unwrap(), &keys[0]);
        let stranger = sign(plain.clone(), &generate_keypair().unwrap());
        let best = sign(plain.clone(), &keys[2]);
        ([plain, stranger, best], Some(admin), roots)
    }

    fn open_with(dir: &Path, roots: &[PublicKey; 2]) -> ObjectStore {
        let mut store = open(dir, &generate_keypair().unwrap()).with_roots(*roots);
        store.copies.heartbeat = None;
        // What these tests look at does not depend on it, and they store a lot.
        store.disk.fsync = false;
        store
    }

    /// Whether files can change places where the object is, which depends on what is mounted.
    fn changes_places(store: &ObjectStore, oid: &str) -> bool {
        crate::fsio::try_swap(&store.path_for(oid).unwrap()).unwrap()
    }

    /// Bring about `way` with the second best copy.
    fn go(way: Way, store: &ObjectStore, [worst, good, _]: &[Value; 3]) -> Result<(), StoreError> {
        let path = store.path_for(&ObjectStore::prepare(worst)?.oid)?;
        match way {
            Way::BackAlone | Way::BackOver => {
                if way == Way::BackOver {
                    leave(store, worst);
                }
                mkdir(path.parent().unwrap())?;
                fs::write(aside_path(&path, 7), stored_bytes(good)).unwrap();
                store.remove_leftovers(Duration::MAX).map(drop)
            }
            Way::Stored => {
                leave(store, worst);
                store.put(good).map(drop)
            }
            Way::Withdrawn => {
                store.put(good)?;
                store.pack()?;
                leave(store, worst);
                store.remove_leftovers(Duration::MAX).map(drop)
            }
        }
    }

    #[test]
    fn the_best_copy_stays_whenever_it_comes() {
        for (way, kind, packs) in WAYS
            .into_iter()
            .flat_map(|w| KINDS.map(|kind| (w, kind)))
            .flat_map(|(w, k)| [(w, k, false), (w, k, true)])
        {
            // It comes at the first point, the second and so on, and then this goes on or is
            // stopped there or at the next one.
            for (comes, stops) in [
                (1, 0),
                (1, 1),
                (1, 2),
                (2, 0),
                (2, 2),
                (2, 3),
                (0, 1),
                (0, 2),
            ] {
                let case = format!("{way:?}-{kind}-{packs}-{comes}-{stops}");
                let dir = Scratch::new(&format!("comes-{case}"));
                let (copies, admin, roots) = ranked(kind);
                let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
                admin.iter().for_each(|admin| _ = a.put(admin).unwrap());
                let best = copies[2].clone();
                let came = std::rc::Rc::new(std::cell::Cell::new(false));
                let (mut point, tell) = (0, came.clone());
                step::on(move || {
                    point += 1;
                    if point == comes {
                        let _ = fs::remove_dir_all(b.root().join("locks/pack.lock"));
                        b.put(&best).unwrap();
                        if packs {
                            b.pack().unwrap();
                        }
                        tell.set(true);
                    }
                    if point == stops {
                        std::panic::resume_unwind(Box::new(()));
                    }
                });
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    go(way, &a, &copies).unwrap();
                }));
                step::off();
                let oid = ObjectStore::prepare(&copies[2]).unwrap().oid;
                let expected = &copies[1 + usize::from(came.get())];
                if done.is_ok() {
                    assert_eq!(
                        a.get(&oid).unwrap().get("sig"),
                        expected.get("sig"),
                        "{case}"
                    );
                }
                assert!(done.is_ok() || stops > 0, "{case}");
                for _ in 0..2 {
                    let left = a.remove_leftovers(Duration::MAX).unwrap();
                    assert_eq!(left.undecided, 0);
                    assert_eq!(
                        a.get(&oid).unwrap().get("sig"),
                        expected.get("sig"),
                        "{case}"
                    );
                    a.pack().unwrap();
                }
                assert!(a.asides().unwrap().is_empty(), "{case}");
                assert!(a.loose_oids().unwrap().is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn a_better_copy_that_comes_before_another_is_placed_stays() {
        for (kind, packs) in KINDS.into_iter().flat_map(|k| [(k, false), (k, true)]) {
            let dir = Scratch::new(&format!("placed-{kind}-{packs}"));
            let ([worst, good, best], admin, roots) = ranked(kind);
            let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
            admin.iter().for_each(|admin| _ = a.put(admin).unwrap());
            let oid = a.put(&worst).unwrap();
            let p = ObjectStore::prepare(&good).unwrap();
            let mut looks = 0;
            let put = a.put_prepared(std::slice::from_ref(&p), |m| {
                if m == Moment::Placing {
                    looks += 1;
                    if looks == 1 {
                        lose_lock(&a);
                        b.put(&best).unwrap();
                        if packs {
                            b.pack().unwrap();
                        }
                    }
                }
            });
            assert!(put.unwrap()[0].existed);
            for _ in 0..2 {
                assert_eq!(a.get(&oid).unwrap().get("sig"), best.get("sig"));
                assert_eq!(removed(&a, Duration::ZERO), 0);
                a.pack().unwrap();
            }
        }
    }

    #[test]
    fn a_displaced_copy_nobody_looked_at_makes_for_another_look_at_the_packs() {
        let dir = Scratch::new("displaced");
        let ([worst, good, best], _, roots) = ranked("membership");
        let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
        let oid = a.put(&worst).unwrap();
        let p = ObjectStore::prepare(&good).unwrap();
        let lock = a.root().join("locks/pack.lock");
        let away = a.root().join("locks/away");
        let mut looks = 0;
        a.put_prepared(std::slice::from_ref(&p), |m| {
            if m == Moment::Placing {
                looks += 1;
                if looks == 1 {
                    // Others were busy, and yet the lock looks as if it was held all along.
                    fs::rename(&lock, &away).unwrap();
                    b.put(&best).unwrap();
                    b.pack().unwrap();
                    leave(&b, &sign(worst.clone(), &generate_keypair().unwrap()));
                    fs::rename(&away, &lock).unwrap();
                }
            }
        })
        .unwrap();
        if !changes_places(&a, &oid) {
            // Nothing tells that there was another copy.
            assert_eq!(removed(&a, Duration::ZERO), 0);
        }
        assert_eq!(a.get(&oid).unwrap().get("sig"), best.get("sig"));
        assert!(a.asides().unwrap().is_empty());
    }

    #[test]
    fn another_copy_than_the_one_compared_is_compared_with_the_pack_again() {
        let dir = Scratch::new("another");
        let ([worst, good, _], _, roots) = ranked("membership");
        let store = open_with(&dir.0, &roots);
        let oid = store.put(&good).unwrap();
        store.pack().unwrap();
        leave(&store, &worst);
        let path = store.path_for(&oid).unwrap();
        let other = stored_bytes(&sign(worst, &generate_keypair().unwrap()));
        let mut other = Some(other);
        step::on(move || {
            if let Some(other) = other.take() {
                fs::write(&path, other).unwrap();
            }
        });
        let _ = store.remove_leftovers(Duration::MAX).unwrap();
        step::off();
        assert_eq!(store.get(&oid).unwrap().get("sig"), good.get("sig"));
    }

    #[test]
    fn copies_are_replaced_where_files_cannot_change_places() {
        for how in [Exchange::Refused, Exchange::Pretended] {
            EXCHANGE.set(how);
            replace_copies(how);
        }
        EXCHANGE.set(Exchange::Real);
    }

    fn replace_copies(how: Exchange) {
        for (way, kind) in WAYS.into_iter().flat_map(|w| KINDS.map(|kind| (w, kind))) {
            let dir = Scratch::new(&format!("{how:?}-{way:?}-{kind}"));
            let (copies, admin, roots) = ranked(kind);
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            go(way, &store, &copies).unwrap();
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            assert_eq!(store.get(&oid).unwrap().get("sig"), copies[1].get("sig"));
            assert!(store.asides().unwrap().is_empty());
            // Without the lock it is left as it is, and compared again.
            let p = ObjectStore::prepare(&copies[2]).unwrap();
            let mut looks = 0;
            store
                .put_prepared(std::slice::from_ref(&p), |m| {
                    if m == Moment::Placing {
                        looks += 1;
                        if looks == 1 {
                            lose_lock(&store);
                        }
                    }
                })
                .unwrap();
            assert_eq!(store.get(&oid).unwrap().get("sig"), copies[2].get("sig"));
            assert!(store.asides().unwrap().is_empty());
        }
        // A better one that came with the lock lost stays, too.
        for kind in KINDS {
            let dir = Scratch::new(&format!("{how:?}-comes-{kind}"));
            let ([worst, good, best], admin, roots) = ranked(kind);
            let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
            admin.iter().for_each(|admin| _ = a.put(admin).unwrap());
            let oid = a.put(&worst).unwrap();
            let p = ObjectStore::prepare(&good).unwrap();
            let mut looks = 0;
            a.put_prepared(std::slice::from_ref(&p), |m| {
                if m == Moment::Placing {
                    looks += 1;
                    if looks == 1 {
                        lose_lock(&a);
                        b.put(&best).unwrap();
                    }
                }
            })
            .unwrap();
            assert_eq!(a.get(&oid).unwrap().get("sig"), best.get("sig"));
        }
    }

    #[test]
    fn a_pack_leaves_out_a_copy_that_is_no_better_than_the_packed_one() {
        // It comes before or after the loose copies are read, and is the worst one or none that
        // can be read.
        for (kind, late, damaged) in KINDS
            .into_iter()
            .flat_map(|r| [(r, false), (r, true)])
            .flat_map(|(r, l)| [(r, l, false), (r, l, true)])
        {
            let case = format!("{kind}-{late}-{damaged}");
            let dir = Scratch::new(&format!("no-better-{case}"));
            let ([worst, good, best], admin, roots) = ranked(kind);
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            let oid = store.put(&best).unwrap();
            store.pack().unwrap();
            let packed = store.read_packed(&oid).unwrap();
            assert_eq!(packed, Some(stored_bytes(&best)));
            for other in 0..2 {
                // Another one is taken away first.
                leave(&store, &good);
                store.put(&operation(other)).unwrap();
                let count = store.pack_at(|step| {
                    let now = if late { Step::Read } else { Step::Reading };
                    if step == now {
                        assert!(!store.path_for(&oid).unwrap().exists(), "{case}");
                        leave(&store, &worst);
                        if damaged {
                            fs::write(store.path_for(&oid).unwrap(), [0xff]).unwrap();
                        }
                    }
                });
                // Read late, it was the packed one that went in again.
                assert!(count.unwrap() >= 1);
                assert_eq!(store.read_packed(&oid).unwrap(), packed, "{case}");
                if damaged {
                    // Nothing but storing it again replaces a copy that cannot be read.
                    store.put(&best).unwrap();
                    store.pack().unwrap();
                } else if !late {
                    assert_eq!(store.read_raw(&oid).unwrap(), stored_bytes(&best), "{case}");
                }
                // By cleaning up, or by the next pack.
                match other {
                    0 => assert_eq!(removed(&store, Duration::ZERO), 0),
                    _ => _ = store.pack().unwrap(),
                }
                assert_eq!(store.read_raw(&oid).unwrap(), stored_bytes(&best), "{case}");
            }
        }
    }

    #[test]
    fn a_loose_copy_that_seems_to_be_missing_is_looked_for_again_before_the_packs() {
        let dir = Scratch::new("missed");
        let ([worst, _, best], _, roots) = ranked("membership");
        let store = open_with(&dir.0, &roots);
        let oid = store.put(&worst).unwrap();
        store.pack().unwrap();
        store.put(&best).unwrap();
        MISSED.set(Some(store.path_for(&oid).unwrap()));
        assert_eq!(store.get(&oid).unwrap().get("sig"), best.get("sig"));
        assert_eq!(MISSED.take(), None);
    }

    #[test]
    fn an_object_is_there_all_the_time_while_its_copies_change() {
        let dir = Scratch::new("all-the-time");
        let (copies, _, roots) = ranked("membership");
        let store = open_with(&dir.0, &roots);
        let oid = store.put(&copies[0]).unwrap();
        // Some mounts without that show a file that is being replaced only in part.
        let whole = changes_places(&store, &oid);
        let done = std::sync::atomic::AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    assert!(store.has(&oid).unwrap());
                    let raw = store.read_raw(&oid).unwrap();
                    assert!(!whole || decode_object(&raw, &oid).is_ok());
                }
            });
            for _ in 0..50 {
                leave_over(&store, &copies[0]);
                store.put(&copies[1]).unwrap();
                store.put(&copies[2]).unwrap();
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        assert_eq!(store.get(&oid).unwrap().get("sig"), copies[2].get("sig"));
    }

    /// [`leave`], in a single step.
    fn leave_over(store: &ObjectStore, copy: &Value) {
        let path = store.path_for(&ObjectStore::prepare(copy).unwrap().oid);
        store
            .disk
            .replace(&path.unwrap(), &stored_bytes(copy))
            .unwrap();
    }

    #[test]
    fn without_a_root_key_a_pack_leaves_out_what_it_cannot_compare() {
        for kind in KINDS {
            let dir = Scratch::new(&format!("leaves-out-{kind}"));
            let ([worst, good, best], admin, roots) = ranked(kind);
            let rooted = open_with(&dir.0, &roots);
            let rootless = ObjectStore::new(&dir.0);
            admin
                .iter()
                .for_each(|admin| _ = rooted.put(admin).unwrap());
            let oid = rooted.put(&best).unwrap();
            assert_eq!(
                rooted.pack().unwrap(),
                1 + usize::from(kind != "membership")
            );
            // Both have a signature, or for a membership none.
            leave(&rooted, if kind == "membership" { &worst } else { &good });
            let files = || names(&rooted.root().join("packs"), false).unwrap();
            let before = files();
            assert_eq!(rootless.pack().unwrap(), 0);
            assert_eq!(files(), before);
            // Other objects go in without it.
            rootless.put(&operation(1)).unwrap();
            assert_eq!(rootless.pack().unwrap(), 1);
            assert_eq!(rootless.loose_oids().unwrap(), std::slice::from_ref(&oid));
            assert_eq!(removed(&rooted, Duration::ZERO), 0);
            for _ in 0..2 {
                assert_eq!(rooted.get(&oid).unwrap().get("sig"), best.get("sig"));
                rooted.pack().unwrap();
            }
            // The same copy, and the first one, can be packed.
            leave(&rooted, &best);
            rootless
                .put(&copies_for("new", &generate_keypair().unwrap()).0)
                .unwrap();
            assert_eq!(rootless.pack().unwrap(), 2);
            assert!(rootless.loose_oids().unwrap().is_empty());
        }
    }

    #[test]
    fn a_pack_that_lost_its_lock_does_not_say_which_copy_is_better() {
        for kind in KINDS {
            let dir = Scratch::new(&format!("lost-judge-{kind}"));
            let ([worst, _, best], admin, roots) = ranked(kind);
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            let oid = store.put(&worst).unwrap();
            store.pack().unwrap();
            store.put(&best).unwrap();
            let count = store.pack_at(|step| {
                if step == Step::Reading {
                    lose_lock(&store);
                }
            });
            assert_eq!(count.unwrap(), 0);
            assert_eq!(store.read_packed(&oid).unwrap(), Some(stored_bytes(&worst)));
            for expected in [1, 0] {
                assert_eq!(store.get(&oid).unwrap().get("sig"), best.get("sig"));
                assert_eq!(store.pack().unwrap(), expected);
            }
        }
    }

    /// Two copies of one object that its member signed with two keys, the second of which is
    /// preferred until its revocation, and what they rest on.
    struct TwoKeys {
        first: Value,
        second: Value,
        members: [Value; 2],
        revocation: Value,
        roots: [PublicKey; 2],
    }

    fn two_keys(kind: &str) -> TwoKeys {
        let [root, other, first, second] = [(); 4].map(|()| generate_keypair().unwrap());
        let member = |key: &Keypair, more: &str| {
            let json = format!(
                r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{}"{more}}}"#,
                key.public_key.replace('\n', "\\n")
            );
            sign(Value::from_json(&json).unwrap(), &root)
        };
        let plain = match kind {
            "redaction" => redaction(),
            _ => Value::from_json(r#"{"type":"operation","actor":{"id":"a"}}"#).unwrap(),
        };
        let mut preferred = sign(plain.clone(), &second);
        if let Value::Obj(m) = &mut preferred
            && let Some(Value::Obj(sig)) = m.get_mut("sig")
        {
            sig.insert("keyId".into(), Value::Str("a".into()));
        }
        TwoKeys {
            first: sign(plain, &first),
            second: preferred,
            members: [member(&first, ""), member(&second, "")],
            revocation: member(&second, r#","revokedAt":"t""#),
            roots: [&root, &other].map(|k| PublicKey::from_pem(&k.public_key).unwrap()),
        }
    }

    /// Where a copy goes away, or out of sight, because another one was chosen.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Goes {
        /// It is replaced, and the members change at this point.
        Replaced(u32),
        /// It is taken from above the packed one, by cleaning up.
        Uncovered(u32),
        /// The same, by packing.
        UncoveredByPack(u32),
        /// It is in the new pack.
        Packed(Step),
        /// The new pack has another one.
        Hidden,
    }

    /// Call `then` once, when this thread gets to the `point`th place for a test to step in.
    fn at_point(point: u32, then: impl Fn() + 'static) {
        let mut reached = 0;
        step::on(move || {
            reached += 1;
            if reached == point {
                then();
            }
        });
    }

    #[test]
    fn a_choice_between_copies_does_not_outlast_the_lock() {
        let ways = [
            Goes::Replaced(1),
            Goes::Replaced(2),
            Goes::Uncovered(1),
            Goes::Uncovered(2),
            Goes::UncoveredByPack(1),
            Goes::UncoveredByPack(2),
            Goes::Packed(Step::Moving),
            Goes::Packed(Step::Moved),
            Goes::Hidden,
        ];
        for (nth, way) in ways.into_iter().enumerate() {
            for kind in ["redaction", "operation"] {
                let case = format!("{kind}-{way:?}");
                let dir = Scratch::new(&format!("outlast-{kind}-{nth}"));
                let keys = two_keys(kind);
                let (a, b) = (
                    open_with(&dir.0, &keys.roots),
                    open_with(&dir.0, &keys.roots),
                );
                a.put_many(&keys.members).unwrap();
                a.pack().unwrap();
                let oid = ObjectStore::prepare(&keys.first).unwrap().oid;

                // Somebody else takes the lock, and the second key is revoked.
                let (first, second) = (keys.first.clone(), keys.second.clone());
                let revoke = move |before: &dyn Fn(&ObjectStore), after: &dyn Fn(&ObjectStore)| {
                    let _ = fs::remove_dir_all(b.root().join("locks/pack.lock"));
                    before(&b);
                    b.put(&keys.revocation).unwrap();
                    after(&b);
                    b.put(&first).unwrap();
                };
                match way {
                    Goes::Replaced(point) => {
                        a.put(&keys.first).unwrap();
                        at_point(point, move || revoke(&|_| (), &|_| ()));
                        a.put(&keys.second).unwrap();
                    }
                    Goes::Uncovered(point) | Goes::UncoveredByPack(point) => {
                        a.put(&keys.second).unwrap();
                        a.pack().unwrap();
                        leave(&a, &keys.first);
                        at_point(point, move || revoke(&|_| (), &|_| ()));
                        match way {
                            Goes::Uncovered(_) => {
                                _ = a.remove_leftovers(Duration::MAX).unwrap();
                            }
                            _ => _ = a.pack().unwrap(),
                        }
                    }
                    Goes::Packed(at) => {
                        a.put(&keys.first).unwrap();
                        let pack = |b: &ObjectStore| {
                            b.put(&second).unwrap();
                            b.pack().unwrap();
                        };
                        let count = a.pack_at(|step| {
                            if step == at {
                                revoke(&pack, &|_| ());
                            }
                        });
                        assert_eq!(count.unwrap(), 1, "{case}");
                    }
                    Goes::Hidden => {
                        a.put(&keys.first).unwrap();
                        a.pack().unwrap();
                        a.put(&keys.second).unwrap();
                        let count = a.pack_at(|step| {
                            if step == Step::Read {
                                revoke(&|_| (), &|b| {
                                    _ = b.remove_leftovers(Duration::MAX).unwrap();
                                });
                            }
                        });
                        assert_eq!(count.unwrap(), 1, "{case}");
                    }
                }
                step::off();
                for _ in 0..2 {
                    let sig = a.get(&oid).unwrap().get("sig").cloned();
                    assert_eq!(sig.as_ref(), keys.first.get("sig"), "{case}");
                    let left = a.remove_leftovers(Duration::MAX).unwrap();
                    assert_eq!(left.undecided, 0, "{case}");
                    a.pack().unwrap();
                }
                assert!(a.asides().unwrap().is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn a_pack_that_comes_late_looks_at_all_that_it_hides() {
        use std::sync::mpsc::channel;

        // The later one loses its lock, too, or not.
        for (kind, lost) in KINDS[1..].iter().flat_map(|k| [(k, true), (k, false)]) {
            let dir = Scratch::new(&format!("hides-{kind}-{lost}"));
            let keys = two_keys(kind);
            let [a, b, c] = [(); 3].map(|()| open_with(&dir.0, &keys.roots));
            c.put_many(&keys.members).unwrap();
            c.pack().unwrap();
            let oid = c.put(&keys.first).unwrap();
            let ((read, is_read), (go, may_go)) = (channel(), channel());
            thread::scope(|scope| {
                // The earlier one of two packs is complete only after the later one has read.
                let earlier = scope.spawn(move || {
                    a.pack_at(|step| {
                        if step == Step::Read {
                            read.send(()).unwrap();
                            may_go.recv().unwrap();
                        }
                    })
                });
                is_read.recv().unwrap();
                lose_lock(&c);
                c.put(&keys.second).unwrap();
                if !lost {
                    c.put(&keys.revocation).unwrap();
                }
                let mut earlier = Some(earlier);
                let later = b.pack_at(|step| {
                    if step == Step::Read {
                        go.send(()).unwrap();
                        assert_eq!(earlier.take().unwrap().join().unwrap().unwrap(), 1);
                        if lost {
                            lose_lock(&c);
                            c.put(&keys.revocation).unwrap();
                            _ = c.remove_leftovers(Duration::MAX).unwrap();
                            let seen = c.get(&oid).unwrap();
                            assert_eq!(seen.get("sig"), keys.first.get("sig"));
                        }
                    }
                });
                assert_eq!(later.unwrap(), if lost { 1 } else { 2 });
            });
            for _ in 0..2 {
                let seen = c.get(&oid).unwrap();
                assert_eq!(seen.get("sig"), keys.first.get("sig"), "{kind} {lost}");
                assert_eq!(removed(&c, Duration::ZERO), 0);
                c.pack().unwrap();
            }
        }
    }

    /// Somebody who follows the object log, and gets an object whenever it is mentioned.
    struct Follower {
        store: ObjectStore,
        oid: String,
        cursor: usize,
        copy: Option<Value>,
    }

    impl Follower {
        fn catch_up(&mut self) {
            let log = self.store.read_obj_log_lines().unwrap();
            if log[self.cursor..].contains(&self.oid) {
                self.copy = self.store.get(&self.oid).ok();
            }
            self.cursor = log.len();
        }
    }

    /// How another copy comes to be the one that is seen.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Comes {
        /// It is stored, and the other one is loose.
        Stored,
        /// The same, but the other one is packed.
        StoredOverPacked,
        /// It was moved aside, and there is no other.
        Back,
        /// The same, but there is a loose one.
        BackOver,
        /// The same, but there is a packed one.
        BackOverPacked,
        /// It is packed, and the other one is taken from above it, by cleaning up.
        Uncovered,
        /// The same, by packing.
        UncoveredByPack,
    }

    #[test]
    fn whoever_follows_the_log_ends_up_with_the_copy_that_is_seen() {
        let ways = [
            Comes::Stored,
            Comes::StoredOverPacked,
            Comes::Back,
            Comes::BackOver,
            Comes::BackOverPacked,
            Comes::Uncovered,
            Comes::UncoveredByPack,
        ];
        for how in [Exchange::Real, Exchange::Refused] {
            for (nth, way) in ways.into_iter().enumerate() {
                for kind in KINDS {
                    let name = format!("follow-{nth}-{kind}");
                    let killed = |point| follow(&name, how, way, kind, point);
                    assert!(!killed(0));
                    // At one point after the other, until there are no more.
                    let points = (1..).take_while(|point| killed(*point)).count();
                    assert!(points > 0, "{way:?}");
                }
            }
        }
    }

    #[test]
    fn a_copy_that_was_out_of_sight_for_a_moment_is_logged_again() {
        for kind in KINDS {
            let dir = Scratch::new(&format!("moment-{kind}"));
            let ([_, good, best], admin, roots) = ranked(kind);
            let [a, b, store] = [(); 3].map(|()| open_with(&dir.0, &roots));
            a.put_many(admin.as_slice()).unwrap();
            a.pack().unwrap();
            let oid = a.put(&good).unwrap();
            let mut follower = Follower {
                store,
                oid: oid.clone(),
                cursor: 0,
                copy: None,
            };
            a.pack_at(|step| match step {
                Step::Moving => {
                    lose_lock(&a);
                    b.put(&best).unwrap();
                }
                Step::Moved => follower.catch_up(),
                _ => {}
            })
            .unwrap();
            follower.catch_up();
            let seen = a.get(&oid).unwrap();
            assert_eq!(seen.get("sig"), best.get("sig"), "{kind}");
            assert_eq!(follower.copy, Some(seen), "{kind}");
        }
    }

    /// Let another copy be seen, and kill whoever does it at the `point`th place to step in.
    /// Returns `false` if that was not reached.
    fn follow(name: &str, how: Exchange, way: Comes, kind: &str, point: u32) -> bool {
        use std::cell::RefCell;
        use std::rc::Rc;

        let case = format!("{how:?} {way:?} {kind} {point}");
        let dir = Scratch::new(name);
        let ([worst, good, _], admin, roots) = ranked(kind);
        let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
        a.put_many(admin.as_slice()).unwrap();
        a.put(&operation(1)).unwrap();
        let oid = ObjectStore::prepare(&worst).unwrap().oid;
        let path = a.path_for(&oid).unwrap();
        match way {
            Comes::Stored | Comes::Back | Comes::BackOver => {}
            Comes::StoredOverPacked | Comes::BackOverPacked => {
                a.put(&worst).unwrap();
                a.pack().unwrap();
            }
            Comes::Uncovered | Comes::UncoveredByPack => {
                a.put(&good).unwrap();
                a.pack().unwrap();
            }
        }
        if !matches!(
            way,
            Comes::StoredOverPacked | Comes::Back | Comes::BackOverPacked
        ) {
            leave(&a, &worst);
        }
        if matches!(way, Comes::Back | Comes::BackOver | Comes::BackOverPacked) {
            mkdir(path.parent().unwrap()).unwrap();
            fs::write(aside_path(&path, 7), stored_bytes(&good)).unwrap();
        }
        a.log_again([oid.as_str()]).unwrap();
        let mut follower = Follower {
            store: b,
            oid: oid.clone(),
            cursor: 0,
            copy: None,
        };
        follower.catch_up();
        let follower = Rc::new(RefCell::new(follower));

        EXCHANGE.set(how);
        let (mut reached, watching) = (0, follower.clone());
        // Where files cannot change places, being killed while somebody follows is too much.
        let watched = how == Exchange::Real || point == 0;
        step::on(move || {
            if watched {
                watching.borrow_mut().catch_up();
            }
            reached += 1;
            assert!(reached != point, "killed");
        });
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match way {
            Comes::Stored | Comes::StoredOverPacked => a.put(&good).map(drop),
            Comes::UncoveredByPack => a.pack().map(drop),
            _ => a.remove_leftovers(Duration::MAX).map(drop),
        }));
        step::off();
        let killed = done.is_err();
        if let Ok(done) = done {
            done.unwrap();
        }
        // Whoever starts next cleans up first.
        removed(&a, Duration::ZERO);
        let mut follower = follower.borrow_mut();
        follower.catch_up();
        let seen = a.get(&oid).unwrap();
        assert_eq!(follower.copy.as_ref(), Some(&seen), "{case}");
        if !(killed && matches!(way, Comes::Stored | Comes::StoredOverPacked)) {
            assert_eq!(seen.get("sig"), good.get("sig"), "{case}");
        }
        EXCHANGE.set(Exchange::Real);
        killed
    }

    #[test]
    fn a_new_operation_does_not_wait_for_the_lock_and_shadows_nothing() {
        let dir = Scratch::new("first");
        let ([worst, good, best], admin, roots) = ranked("operation");
        let (mut a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
        a.copies.max_wait = Duration::from_millis(50);
        a.put(&admin.unwrap()).unwrap();
        let held = b.lock_copies().unwrap();
        let puts = a.put_many(&[worst.clone(), operation(1)]).unwrap();
        assert!(puts.iter().all(|p| !p.existed && !p.replaced));
        // The same again, or a worse one, has nothing to wait for either.
        a.put(&worst).unwrap();
        assert!(matches!(a.put(&best), Err(StoreError::LockTimeout(_))));
        let oid = &puts[0].oid;
        assert_eq!(a.get(oid).unwrap().get("sig"), None);
        // What is new is stored and logged all the same.
        let more = [operation(2), best.clone()];
        assert!(matches!(a.put_many(&more), Err(StoreError::LockTimeout(_))));
        assert_eq!(a.read_op_log().unwrap().len(), 3);
        drop(held);
        let puts = a.put_many(&[good, best.clone(), operation(1)]).unwrap();
        let told: Vec<_> = puts.iter().map(|p| (p.existed, p.replaced)).collect();
        assert_eq!(told, [(true, true), (true, true), (true, false)]);
        assert_eq!(a.get(oid).unwrap().get("sig"), best.get("sig"));
        assert!(!a.put_many(&[best]).unwrap()[0].replaced);
        assert_eq!(a.read_obj_log().unwrap().len(), 4);
    }

    #[test]
    fn a_first_copy_that_comes_late_is_compared_with_the_others() {
        // Another one comes right before it, and is in place or in a pack by then.
        for (first, packs) in [(true, false), (true, true), (false, false), (false, true)] {
            let dir = Scratch::new(&format!("late-{first}-{packs}"));
            let ([_, good, best], admin, roots) = ranked("operation");
            let (a, b) = (open_with(&dir.0, &roots), open_with(&dir.0, &roots));
            a.put(&admin.unwrap()).unwrap();
            let (late, early) = if first {
                (&good, &best)
            } else {
                (&best, &good)
            };
            let objects = [late, &operation(1)].map(|o| ObjectStore::prepare(o).unwrap());
            let mut came = 0;
            let puts = a
                .put_prepared(&objects, |m| {
                    if m == Moment::PlacingFirst {
                        came += 1;
                        b.put(early).unwrap();
                        if packs {
                            b.pack().unwrap();
                        }
                    }
                })
                .unwrap();
            assert_eq!((came, puts.len()), (1, 2));
            for _ in 0..2 {
                let stored = a.get(&objects[0].oid).unwrap();
                assert_eq!(stored.get("sig"), best.get("sig"), "{first}-{packs}");
                assert_eq!(removed(&a, Duration::ZERO), 0);
                a.pack().unwrap();
            }
            assert_eq!(a.read_op_log().unwrap().len(), 2);
        }
    }

    /// A damaged blob, and the records that name it, stored together while the lock is taken.
    #[test]
    fn a_damaged_blob_is_left_alone_if_what_names_it_comes_with_it() {
        let (dir, root) = (Scratch::new("named"), generate_keypair().unwrap());
        let (mut a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        a.copies.max_wait = Duration::from_millis(50);
        let blob = r#"{"type":"blob","data":"eA==","encoding":"base64"}"#;
        let blob = Value::from_json(blob).unwrap();
        let oid = a.put(&blob).unwrap();
        fs::write(a.path_for(&oid).unwrap(), [0xff]).unwrap();
        let named = |body: &str| Value::from_json(&body.replace("OID", &oid)).unwrap();
        let red = named(r#"{"type":"redaction","blobOid":"OID","reason":"r","by":"a"}"#);
        let undo = named(r#"{"type":"undo","purged":["OID"]}"#);

        let held = b.lock_copies().unwrap();
        // Next to each other, or too far apart for one chunk, and with a membership or without.
        for (between, member) in [(0, false), (300, false), (0, true), (300, true)] {
            let mut objects = vec![blob.clone()];
            objects.extend((0..between).map(operation));
            objects.extend(member.then(|| copies(&root).1));
            objects.push(red.clone());
            assert!(matches!(
                a.put_many(&objects),
                Err(StoreError::LockTimeout(_))
            ));
            assert!(a.get(&oid).is_err());
        }
        // The batch learns of the redaction after it took the blob, or before.
        let mut batch = a.batch();
        batch.put(&blob).unwrap();
        batch.put(&red).unwrap();
        assert!(matches!(batch.commit(), Err(StoreError::LockTimeout(_))));
        assert!(a.get(&oid).is_err());
        let mut batch = a.batch();
        batch.put(&red).unwrap();
        assert!(matches!(batch.put(&blob), Err(StoreError::Unreadable(o)) if o == oid));
        drop(batch);
        drop(held);

        for record in [undo, red] {
            let puts = a.put_many(&[blob.clone(), record.clone()]).unwrap();
            assert!(puts[0].unreadable && !puts[1].unreadable);
            assert!(a.get(&oid).is_err());
            a.delete_object(&puts[1].oid).unwrap();
        }
        // Nothing names it any more.
        a.put_many(&[blob.clone(), operation(1)]).unwrap();
        assert_eq!(a.get(&oid).unwrap().get("data"), blob.get("data"));
    }

    /// Wait until `oid` is in the object log of `store`.
    fn wait_for_log(store: &ObjectStore, oid: &str) {
        let start = std::time::Instant::now();
        while !store.read_obj_log().unwrap().iter().any(|o| o == oid) {
            assert!(start.elapsed() < Duration::from_secs(10), "not logged");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn what_is_in_place_is_logged_before_waiting_for_the_lock() {
        let (dir, root) = (Scratch::new("logged"), generate_keypair().unwrap());
        let (a, b) = (open_quiet(&dir.0, &root), open(&dir.0, &root));
        let objects = [
            operation(1),
            copies_for("x", &root).0,
            copies_for("y", &root).0,
        ]
        .map(|o| ObjectStore::prepare(&o).unwrap());
        thread::scope(|scope| {
            let held = b.lock_copies().unwrap();
            let (a, b, objects) = (&a, &b, &objects);
            let writer = scope.spawn(move || {
                let mut looks = 0;
                a.put_prepared(objects, |m| {
                    if m != Moment::Renewed {
                        return;
                    }
                    looks += 1;
                    if looks == 2 {
                        lose_lock(a);
                        let held = b.lock_copies().unwrap();
                        // The first membership is in place, the second has to wait.
                        scope.spawn(move || {
                            wait_for_log(b, &objects[1].oid);
                            assert!(!b.has(&objects[2].oid).unwrap());
                            drop(held);
                        });
                    }
                })
                .unwrap()
            });
            wait_for_log(b, &objects[0].oid);
            assert!(!b.has(&objects[1].oid).unwrap());
            drop(held);
            assert_eq!(writer.join().unwrap().len(), 3);
        });
        assert_eq!(a.read_obj_log().unwrap().len(), 3);
    }

    #[test]
    fn a_membership_waits_for_a_pack_that_takes_long() {
        let (dir, root) = (Scratch::new("waits"), generate_keypair().unwrap());
        let (a, b) = (open(&dir.0, &root), open(&dir.0, &root));
        let (plain, signed) = copies(&root);
        let oid = a.put(&plain).unwrap();
        thread::scope(|scope| {
            let mut writer = None;
            a.pack_then(
                || (),
                || {
                    let put = scope.spawn(|| b.put(&signed).unwrap());
                    thread::sleep(b.copies.stale * 3);
                    assert!(!put.is_finished());
                    writer = Some(put);
                },
            )
            .unwrap();
            assert_eq!(writer.unwrap().join().unwrap(), oid);
        });
        assert_eq!(a.get(&oid).unwrap().get("sig"), signed.get("sig"));
    }

    #[test]
    fn the_lock_on_copies_is_refreshed_well_before_it_expires() {
        let opts = ObjectStore::new("unused").copies;
        assert!(opts.heartbeat.is_some_and(|every| every * 3 <= opts.stale));
        // Other processes judge the lock by the default.
        assert!(opts.stale <= LockOptions::default().stale);
    }

    /// Write the pack `n` with one copy each of some objects.
    fn write_pack(store: &ObjectStore, n: usize, copies: &[&Value]) {
        let (mut index, mut data) = (String::new(), Vec::new());
        for copy in copies {
            let (oid, raw) = (ObjectStore::prepare(copy).unwrap().oid, stored_bytes(copy));
            index += &format!("{oid} {} {}\n", data.len(), raw.len());
            data.extend(raw);
        }
        let base = store.root().join(format!("packs/pack-{n}"));
        mkdir(base.parent().unwrap()).unwrap();
        fs::write(base.with_extension("pack"), data).unwrap();
        fs::write(base.with_extension("idx"), index).unwrap();
    }

    /// Every order of two or three copies in as many packs, and four with the best one in each place. The
    /// last one may be loose. The numbers are places in what [`ranked`] returns.
    fn orders() -> Vec<(Vec<usize>, bool)> {
        let mut orders: Vec<_> = (0..27).map(|n| vec![n / 9, n / 3 % 3, n % 3]).collect();
        orders.extend((0..9).map(|n| vec![n / 3, n % 3]));
        orders.extend((0..4).map(|best| {
            let mut order = vec![0, 1, 0, 0];
            order.rotate_left(best);
            order[best] = 2;
            order
        }));
        let both = |order: Vec<usize>| [(order.clone(), false), (order, true)];
        orders.into_iter().flat_map(both).collect()
    }

    fn lay_out(store: &ObjectStore, copies: &[Value; 3], order: &[usize], loose: bool) {
        let packed = order.len() - usize::from(loose);
        for (n, &copy) in order[..packed].iter().enumerate() {
            write_pack(store, n, &[&copies[copy]]);
        }
        if loose {
            leave(store, &copies[order[packed]]);
        }
    }

    #[test]
    fn copies_in_several_packs_are_compared() {
        for kind in KINDS {
            let (copies, admin, roots) = ranked(kind);
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            for (order, loose) in orders() {
                let case = format!("{kind}-{order:?}-{loose}");
                let dir = Scratch::new("several");
                let store = open_with(&dir.0, &roots);
                admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
                lay_out(&store, &copies, &order, loose);
                store.fsck(true).unwrap();

                let sig = || store.get(&oid).unwrap().get("sig").cloned();
                let best = &copies[*order.iter().max().unwrap()];
                let seen = copies[*order.last().unwrap()].get("sig");
                let better = seen != best.get("sig");
                assert_eq!(sig().as_ref(), seen, "{case}");
                let before = store.fsck(false).unwrap();
                assert_eq!(before.outranked.len(), usize::from(better), "{case}");
                assert_eq!(before.ok(), !better);
                let lines = store.read_obj_log_lines().unwrap().len();

                let mut done = store.compare_copies().unwrap();
                assert_eq!((done.replaced, done.lost.count), (usize::from(better), 0));
                for _ in 0..2 {
                    assert_eq!(sig().as_ref(), best.get("sig"), "{case}");
                    assert!(store.fsck(false).unwrap().ok(), "{case}");
                    // Once for the change, and not for looking again.
                    let now = store.read_obj_log_lines().unwrap().len();
                    assert!(now - lines >= usize::from(better), "{case}");
                    done = store.compare_copies().unwrap();
                    assert_eq!(done, crate::Comparison::default(), "{case}");
                    let after = store.read_obj_log_lines().unwrap().len();
                    assert_eq!(after, now, "{case}");
                    _ = store.remove_leftovers(Duration::ZERO).unwrap();
                    store.pack().unwrap();
                }
                assert!(!store.path_for(&oid).unwrap().exists(), "{case}");
            }
        }
    }

    #[test]
    fn comparing_copies_goes_on_after_it_was_stopped() {
        for (kind, loose) in KINDS.into_iter().flat_map(|k| [(k, false), (k, true)]) {
            let (copies, admin, roots) = ranked(kind);
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            for stops in 1.. {
                let case = format!("{kind}-{loose}-{stops}");
                let dir = Scratch::new("stopped");
                let store = open_with(&dir.0, &roots);
                admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
                lay_out(&store, &copies, &[1, 2, 1, 0], loose);
                store.fsck(true).unwrap();
                let lines = store.read_obj_log_lines().unwrap().len();
                let mut point = 0;
                step::on(move || {
                    point += 1;
                    if point == stops {
                        std::panic::resume_unwind(Box::new(()));
                    }
                });
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    store.compare_copies().unwrap()
                }));
                step::off();
                let store = open_with(&dir.0, &roots);
                _ = store.remove_leftovers(Duration::ZERO).unwrap();
                _ = store.compare_copies().unwrap();
                assert_eq!(
                    store.get(&oid).unwrap().get("sig"),
                    copies[2].get("sig"),
                    "{case}"
                );
                assert!(store.asides().unwrap().is_empty(), "{case}");
                let now = store.read_obj_log_lines().unwrap();
                assert!(now[lines..].contains(&oid), "{case}");
                if done.is_ok() {
                    assert!(stops > 1, "{case}");
                    break;
                }
            }
        }
    }

    #[test]
    fn who_is_an_admin_does_not_depend_on_which_copy_is_read() {
        let keys = [(); 2].map(|()| generate_keypair().unwrap());
        let member = |revoked: &str| {
            let key = keys[1].public_key.replace('\n', "\\n");
            let json = format!(
                r#"{{"type":"membership","actorId":"a","role":"admin","publicKey":"{key}"{revoked}}}"#
            );
            Value::from_json(&json).unwrap()
        };
        let plain = member(r#","revokedAt":"t""#);
        let copies = [
            plain.clone(),
            sign(plain.clone(), &keys[1]),
            sign(plain, &keys[0]),
        ];
        for (order, loose) in orders() {
            let dir = Scratch::new("admin");
            let store = open(&dir.0, &keys[0]);
            store.put(&sign(member(""), &keys[0])).unwrap();
            assert!(!Admins::load(&store).unwrap().is_empty());
            lay_out(&store, &copies, &order, loose);
            let admins = Admins::load(&store).unwrap();
            let revoked = order.contains(&2);
            assert_eq!(admins.is_empty(), revoked, "{order:?} {loose}");
            assert_eq!(admins.unverified.is_empty(), revoked, "{order:?} {loose}");
        }
    }

    #[test]
    fn without_a_root_key_copies_in_several_packs_stay_as_they_are() {
        for kind in KINDS {
            let (dir, (copies, admin, roots)) = (Scratch::new("no-key"), ranked(kind));
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            lay_out(&store, &copies, &[2, 1, 0], false);
            let without = ObjectStore::new(&dir.0);
            let done = without.compare_copies().unwrap();
            assert_eq!((done.replaced, done.undecided.count), (0, 1));
            assert!(done.lost.is_empty() && !without.fsck(false).unwrap().is_damaged());
            assert!(without.fsck(false).unwrap().outranked.is_empty());
            // The keys may come later, or others.
            for (roots, best) in [([roots[1]; 2], 1), (roots, 2)] {
                if kind != "membership" && best == 1 {
                    continue;
                }
                let store = open_with(&dir.0, &roots);
                assert_eq!(store.compare_copies().unwrap().replaced, 1, "{kind}");
                let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
                let sig = store.get(&oid).unwrap().get("sig").cloned();
                assert_eq!(sig.as_ref(), copies[best].get("sig"), "{kind}");
                store.pack().unwrap();
            }
        }
    }

    #[test]
    fn a_copy_that_cannot_be_read_gives_way_to_a_good_one_or_is_told() {
        for kind in KINDS {
            let (dir, (copies, admin, roots)) = (Scratch::new("unread"), ranked(kind));
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            lay_out(&store, &copies, &[2, 0], false);
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            let spoil = |n: usize| {
                let file = store.root().join(format!("packs/pack-{n}.pack"));
                let len = fs::metadata(&file).unwrap().len() as usize;
                fs::write(file, vec![0xff; len]).unwrap();
            };
            spoil(0);
            let done = store.compare_copies().unwrap();
            assert_eq!(
                (done.replaced, done.lost.first),
                (0, vec![oid.clone()]),
                "{kind}"
            );
            write_pack(&store, 2, &[&copies[2]]);
            write_pack(&store, 3, &[&copies[0]]);
            spoil(3);
            let store = open_with(&dir.0, &roots);
            let done = store.compare_copies().unwrap();
            assert_eq!((done.replaced, done.lost.count), (1, 0), "{kind}");
            assert_eq!(store.get(&oid).unwrap().get("sig"), copies[2].get("sig"));
        }
    }

    #[test]
    fn what_may_have_lost_its_signature_is_told_by_name() {
        for kind in KINDS {
            let (copies, admin, roots) = ranked(kind);
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            // Where the damage is, and what else there is: in later packs, or loose.
            for (loose, visible) in [(false, 0), (true, 0), (false, 1), (true, 1), (true, 2)] {
                let case = format!("{kind}-{loose}-{visible}");
                let dir = Scratch::new("lost-sig");
                let store = open_with(&dir.0, &roots);
                admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
                lay_out(&store, &copies, &[2, visible], loose);
                store.fsck(true).unwrap();
                assert!(!store.fsck(false).unwrap().is_damaged(), "{case}");
                assert!(Admins::load(&store).is_ok(), "{case}");
                // The content stays readable, but is not what it was.
                let file = store.root().join("packs/pack-0.pack");
                let mut data = fs::read(&file).unwrap();
                let at = data.windows(4).position(|w| w == b"type").unwrap() - 1;
                data[at + 1] ^= 1;
                fs::write(&file, data).unwrap();

                // Of a membership the second best one is signed by a root, too.
                let confirmed = visible == 2 || visible == 1 && kind == "membership";
                let report = store.fsck(false).unwrap();
                assert_eq!(report.is_damaged(), !confirmed, "{case}");
                assert_eq!(report.lost.first.contains(&oid), !confirmed, "{case}");
                let done = store.compare_copies().unwrap();
                assert_eq!(done.lost, report.lost, "{case}");
                assert_eq!(
                    Admins::load(&store).is_err(),
                    kind == "membership" && !confirmed
                );
                // Signatures mean nothing without root keys, and nobody is an admin.
                let without = ObjectStore::new(&dir.0);
                assert!(!without.fsck(false).unwrap().is_damaged(), "{case}");
                assert_eq!(without.compare_copies().unwrap().undecided.count, 1);
                assert!(Admins::load(&without).unwrap().is_empty());

                // It comes from a peer again.
                store.put(&copies[2]).unwrap();
                assert!(store.compare_copies().unwrap().lost.is_empty(), "{case}");
                assert!(store.fsck(false).unwrap().ok(), "{case}");
                assert!(Admins::load(&store).is_ok(), "{case}");
            }
        }
    }

    #[test]
    fn a_damaged_loose_copy_stays_until_a_confirmed_one_comes() {
        for kind in KINDS {
            let (dir, (copies, admin, roots)) = (Scratch::new("stays"), ranked(kind));
            let store = open_with(&dir.0, &roots);
            admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
            lay_out(&store, &copies, &[0, 2], true);
            let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
            fs::write(store.path_for(&oid).unwrap(), [0xff; 9]).unwrap();
            for _ in 0..2 {
                let done = store.compare_copies().unwrap();
                assert_eq!(
                    (done.replaced, &done.lost.first[..]),
                    (0, &[oid.clone()][..])
                );
                assert!(store.fsck(true).unwrap().is_damaged());
            }
            write_pack(&store, 1, &[&copies[2]]);
            let done = store.compare_copies().unwrap();
            assert_eq!((done.replaced, done.lost.count), (1, 0), "{kind}");
            assert!(store.fsck(false).unwrap().ok(), "{kind}");
        }
    }

    #[test]
    fn a_damaged_loose_copy_is_not_cleaned_up_unless_a_confirmed_one_is_packed() {
        // The content is readable, but not what it was; or nothing is.
        let spoiled = |copy: &Value| {
            let mut raw = stored_bytes(copy);
            let at = raw.windows(5).position(|w| w == b"\x64type").unwrap();
            raw[at + 1] ^= 1;
            raw
        };
        for (kind, readable) in KINDS.into_iter().flat_map(|k| [(k, false), (k, true)]) {
            for packed in 0..3 {
                for way in 0..3 {
                    let case = format!("{kind}-{readable}-{packed}-{way}");
                    let (dir, (copies, admin, roots)) = (Scratch::new("cleaned"), ranked(kind));
                    let store = open_with(&dir.0, &roots);
                    admin.iter().for_each(|admin| _ = store.put(admin).unwrap());
                    lay_out(&store, &copies, &[packed, 2], true);
                    store.fsck(true).unwrap();
                    let oid = ObjectStore::prepare(&copies[0]).unwrap().oid;
                    let path = store.path_for(&oid).unwrap();
                    let damaged = match readable {
                        true => spoiled(&copies[2]),
                        false => vec![0xff; 9],
                    };
                    fs::write(&path, &damaged).unwrap();

                    match way {
                        0 => _ = store.remove_leftovers(Duration::ZERO).unwrap(),
                        1 => _ = store.pack().unwrap(),
                        _ => {
                            _ = store.remove_leftovers(Duration::ZERO).unwrap();
                            store.pack().unwrap();
                            _ = store.remove_leftovers(Duration::ZERO).unwrap();
                        }
                    }
                    // Of a membership the second best one is signed by a root, too.
                    let confirmed = packed == 2 || packed == 1 && kind == "membership";
                    if !confirmed {
                        assert_eq!(fs::read(&path).unwrap(), damaged, "{case}");
                    }
                    let done = store.compare_copies().unwrap();
                    assert_eq!(done.lost.is_empty(), confirmed, "{case}");
                    let report = store.fsck(true).unwrap();
                    assert_eq!(report.is_damaged(), !confirmed, "{case}");
                    let admins = Admins::load(&store);
                    assert_eq!(
                        admins.is_err(),
                        kind == "membership" && !confirmed,
                        "{case}"
                    );

                    // It comes from a peer again.
                    store.put(&copies[2]).unwrap();
                    assert!(store.compare_copies().unwrap().lost.is_empty(), "{case}");
                    assert!(store.fsck(true).unwrap().corrupt.is_empty(), "{case}");
                    let sig = store.get(&oid).unwrap().get("sig").cloned();
                    assert_eq!(sig.as_ref(), copies[2].get("sig"), "{case}");
                }
            }
        }
    }

    #[test]
    fn a_pack_that_parted_from_its_index_is_asked_for_signatures() {
        let (copies, admin, roots) = ranked("operation");
        let admin = admin.unwrap();
        let first = operation(1);
        let oids = [&first, &copies[0], &admin].map(|v| ObjectStore::prepare(v).unwrap().oid);
        let dir = Scratch::new("parted");
        let store = open_with(&dir.0, &roots);
        write_pack(&store, 0, &[&first, &operation(2), &copies[0], &admin]);
        let base = store.root().join("packs/pack-0");
        let index = fs::read_to_string(base.with_extension("idx")).unwrap();
        fs::write(base.with_extension("idx"), index.trim_end()).unwrap();
        assert!(oids.iter().all(|oid| store.get(oid).is_ok()));

        // Another object than the index says, of the same length.
        let mut data = fs::read(base.with_extension("pack")).unwrap();
        let at = stored_bytes(&first).len();
        let other = stored_bytes(&operation(3));
        data[at..at + other.len()].copy_from_slice(&other);
        data[at + other.len() - 1] ^= 1;
        fs::write(base.with_extension("pack"), &data).unwrap();
        let store = open_with(&dir.0, &roots);
        assert!(store.get(&oids[0]).is_ok() && store.get(&oids[2]).is_ok());
        assert!(matches!(
            store.get(&oids[1]),
            Err(StoreError::Corrupt { .. })
        ));
        assert_eq!(store.list_oids(None).unwrap().len(), 4);
        // It does not hide what is certain, and one that is confirmed is compared.
        write_pack(&store, 1, &[&copies[0]]);
        assert!(store.get(&oids[1]).is_ok());
        // That one, and the object that is gone.
        assert_eq!(store.compare_copies().unwrap().lost.count, 2);
    }
}
