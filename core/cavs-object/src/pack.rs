//! Many objects in one file.
//!
//! A loose store spends a file — an inode, a directory entry, a block — on
//! every object, and the objects that are large in count are the small ones:
//! tree pages, commits, payloads of a few hundred bytes. A million of them is
//! a million files to create, to back up and to copy. A pack is the same
//! objects end to end in one file, with an index beside it that says where
//! each one starts.
//!
//! Packing is something done to a store afterwards, never a second way of
//! writing to it. An object always arrives loose, exactly as it did before
//! packs existed; [`FsObjectStore::repack`] moves the loose objects it finds
//! into a pack, and a read looks at the loose file first and at the packs
//! second. That keeps the write path free of any lock on a shared file, and it
//! means the same object in both places is never a problem to solve, only a
//! file to delete later.
//!
//! ```text
//! packs/pack-<name>.pack   the objects
//! packs/pack-<name>.idx    where each one is
//! packs/pack-<name>.del    the ones that were removed since
//! ```
//!
//! `<name>` is taken from the hash of the pack's content, so packing the same
//! objects twice gives the same file under the same name.
//!
//! Nothing in a pack is ever edited. An object is removed by appending its id
//! to the pack's tombstone file, and its bytes go when
//! [`FsObjectStore::compact_packs`] writes the pack again without them. Every
//! change is made in an order a crash cannot hurt: the new file is complete
//! and synced before it gets its name, a pack gets its name before its index
//! does, and whatever a new file replaces is deleted only once the new one
//! and its name are durable — whatever the store's own durability, because
//! what is deleted may have been durable itself. A crash at any point leaves
//! an object in two places, never in none.
//!
//! A pack has an age, and it matters: a collection keeps anything written
//! recently, and an object that is only in a pack has no timestamp but its
//! pack's. So a pack is stamped with the time its youngest object was stored,
//! not the time the pack was made, and an object stored again after it was
//! packed is packed again rather than merely deleted. Moving an object into a
//! pack, or from one pack to another, never makes it look older than it is —
//! and never younger than the youngest thing it now shares a file with.
//!
//! The index is a convenience and is treated as one. It carries its own
//! checksum and the checksum of the pack it was built for, and one that fails
//! either — or is not there at all — is set aside. Nothing is lost by that: a
//! pack says of itself everything its index says, so the index is worked out
//! again from the pack, in memory for the handle that found it missing and
//! back on disk at the next repack or compaction. A pack file is therefore
//! never a leftover to be cleared, with an index or without. What either
//! index says about an object is checked the same way a loose file is: the
//! bytes are hashed and compared with the id before anyone gets them.
//!
//! A pack that cannot be read at all — it will not open, it fails its own
//! checksum and has no index to open it by, its tombstones cannot be read —
//! is a different matter, and the one place a store has to refuse to answer.
//! It may hold anything. So while there is one, an object the store does not
//! find is [`ObjectError::UnreadablePack`] and not an absence, and nothing is
//! deleted: not by a collection, which would take everything a commit in
//! that pack was keeping alive, nor by a repack, a compaction, an unpack or a
//! removal. The pack is tried again at the next lookup, so a cause that
//! passes — too many open files, a permission — passes for the store too.
//!
//! Packing is always asked for. Nothing in this crate packs a store on its
//! own, and [`FsObjectStore::unpack`] turns a packed store back into loose
//! objects, for the one case that needs it: a build from before packs reads
//! only loose objects, and must never be pointed at a store that has any.
//!
//! One caveat belongs here rather than in a footnote. A repack, a compaction,
//! a collection and a removal each assume nobody else is rearranging the same
//! store. Within one [`FsObjectStore`] that is enforced; between two
//! processes it is the business of whatever already keeps two writers off the
//! same references. A second handle that only reads and writes objects needs
//! no such care: it notices the packs directory changed and reads it again.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime};

use crate::envelope::{DecodeLimits, ObjectEnvelope};
use crate::error::{ObjectError, Result};
use crate::id::{HashAlgorithm, ObjectId, ObjectKind};
use crate::store::{
    io_err, sync_directory, sync_directory_strictly, sync_file, writer_suffix, Durability,
    FsObjectStore, StoredObject, Taken, UnreadPacks, STORE_FORMAT_V1,
};
use crate::walk::ObjectNode;

/// Magic at the head of every pack file.
pub const PACK_MAGIC: &[u8; 8] = b"CAVSPCK\x01";
/// Magic at the head of every pack index.
pub const PACK_INDEX_MAGIC: &[u8; 8] = b"CAVSPIX\x01";
/// Version of the pack, index and tombstone formats.
pub const PACK_FORMAT_V1: u16 = 1;

/// Magic and version.
const PACK_HEADER_LEN: u64 = 8 + 2;
/// Kind tag and length, ahead of each object's bytes.
const RECORD_HEADER_LEN: u64 = 4 + 8;
const CHECKSUM_LEN: usize = 32;
/// An id as stored: the hash algorithm, then the digest.
const ID_LEN: usize = 1 + 32;
/// Magic, version, the pack's checksum and the entry count.
const INDEX_HEADER_LEN: usize = 8 + 2 + CHECKSUM_LEN + 8;
/// Id, kind tag, offset and length.
const INDEX_ENTRY_LEN: usize = ID_LEN + 4 + 8 + 8;
/// Id, then a checksum of it.
const TOMBSTONE_LEN: usize = ID_LEN + 8;
const TOMBSTONE_DOMAIN: &[u8] = b"cavs-pack-tombstone-v1";

/// How long after a change to the packs directory its timestamp is not taken
/// as proof that nothing changed since. A filesystem stamps a directory no
/// finer than its clock ticks, so a scan made that soon after a change cannot
/// tell a second change from none.
///
/// The tick is two seconds on the coarsest filesystem still in use, and a
/// stamp on a whole second is taken to come from one of those. Any other
/// stamp comes from a filesystem that keeps fractions, where the tick is the
/// kernel's and a hundredth of a second at the outside.
const UNSETTLED_COARSE: Duration = Duration::from_secs(3);
const UNSETTLED_FINE: Duration = Duration::from_millis(100);
/// How many times a scan starts over because the directory changed under it.
const SCAN_ATTEMPTS: usize = 4;
/// How long a pack that was read from end to end and found damaged is taken
/// to be damaged still, before it is read from end to end again.
const REVERIFY_AFTER: Duration = Duration::from_secs(5);

/// Where one object is inside a pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Entry {
    id: ObjectId,
    tag: u32,
    /// Of the canonical bytes, past the record header.
    offset: u64,
    len: u64,
}

impl Entry {
    /// What the object occupies in the pack, header included.
    fn record_len(&self) -> u64 {
        RECORD_HEADER_LEN + self.len
    }
}

fn id_bytes(id: &ObjectId) -> [u8; ID_LEN] {
    let mut out = [0u8; ID_LEN];
    out[0] = id.algorithm.code();
    out[1..].copy_from_slice(&id.digest);
    out
}

fn checksum_of(bytes: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut hasher = cavs_hash::Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

/// One tombstone: the id, and a checksum that ties it to this pack.
///
/// The checksum is what lets the file be append-only without being fragile. A
/// crash mid-append leaves a record that does not check, and it is skipped;
/// a tombstone file put beside the wrong pack buries nothing.
fn tombstone_record(pack: &[u8; CHECKSUM_LEN], id: &ObjectId) -> [u8; TOMBSTONE_LEN] {
    let id = id_bytes(id);
    let mut hasher = cavs_hash::Hasher::new();
    hasher.update(TOMBSTONE_DOMAIN);
    hasher.update(pack);
    hasher.update(&id);
    let mut out = [0u8; TOMBSTONE_LEN];
    out[..ID_LEN].copy_from_slice(&id);
    out[ID_LEN..].copy_from_slice(&hasher.finalize()[..8]);
    out
}

/// The ids a tombstone file buries. Records are a fixed size, so one that
/// does not check costs only itself and the rest are still read.
fn parse_tombstones(pack: &[u8; CHECKSUM_LEN], raw: &[u8]) -> HashSet<ObjectId> {
    let mut out = HashSet::new();
    for record in raw.as_chunks::<TOMBSTONE_LEN>().0 {
        let Some(algorithm) = HashAlgorithm::from_code(record[0]) else {
            continue;
        };
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&record[1..ID_LEN]);
        let id = ObjectId::new(algorithm, digest);
        if tombstone_record(pack, &id) == *record {
            out.insert(id);
        }
    }
    out
}

/// The ids removed from one pack, and how much of its tombstone file they
/// were read from.
#[derive(Default)]
struct Tombstones {
    ids: HashSet<ObjectId>,
    /// The file only ever grows while it keeps its name, so a different
    /// length is another handle having removed something.
    file_len: u64,
}

fn read_tombstones(path: &Path, pack: &[u8; CHECKSUM_LEN]) -> std::io::Result<Tombstones> {
    match fs::read(path) {
        Ok(raw) => Ok(Tombstones {
            ids: parse_tombstones(pack, &raw),
            file_len: raw.len() as u64,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Tombstones::default()),
        Err(e) => Err(e),
    }
}

/// Read exactly `buf.len()` bytes at `offset`, without a shared cursor: many
/// threads read one pack through one handle.
fn read_exact_at(file: &fs::File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(file, buf, offset);
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(file, buf, offset);
        match read {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Why a pack was not loaded.
enum Unusable {
    /// Retired between being listed and being opened. Not worth a report.
    Gone,
    Because(String),
    /// As `Because`, and it took reading the whole pack to find out.
    Damaged(String),
}

/// An index, as the bytes of its file: where each of `entries` is in the pack
/// that ends in `checksum`. The entries are in id order.
fn encode_index(checksum: &[u8; CHECKSUM_LEN], entries: &[Entry]) -> Vec<u8> {
    let mut index =
        Vec::with_capacity(INDEX_HEADER_LEN + entries.len() * INDEX_ENTRY_LEN + CHECKSUM_LEN);
    index.extend_from_slice(PACK_INDEX_MAGIC);
    index.extend_from_slice(&PACK_FORMAT_V1.to_le_bytes());
    index.extend_from_slice(checksum);
    index.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for entry in entries {
        index.extend_from_slice(&id_bytes(&entry.id));
        index.extend_from_slice(&entry.tag.to_le_bytes());
        index.extend_from_slice(&entry.offset.to_le_bytes());
        index.extend_from_slice(&entry.len.to_le_bytes());
    }
    let trailer = checksum_of(&index);
    index.extend_from_slice(&trailer);
    index
}

/// The `i`th entry of an index whose length has been checked.
fn entry_at(index: &[u8], i: usize) -> Option<Entry> {
    let at = INDEX_HEADER_LEN + i * INDEX_ENTRY_LEN;
    let raw = &index[at..at + INDEX_ENTRY_LEN];
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&raw[1..ID_LEN]);
    let mut word = [0u8; 8];
    word.copy_from_slice(&raw[ID_LEN + 4..ID_LEN + 12]);
    let offset = u64::from_le_bytes(word);
    word.copy_from_slice(&raw[ID_LEN + 12..]);
    let len = u64::from_le_bytes(word);
    Some(Entry {
        id: ObjectId::new(HashAlgorithm::from_code(raw[0])?, digest),
        tag: u32::from_le_bytes([
            raw[ID_LEN],
            raw[ID_LEN + 1],
            raw[ID_LEN + 2],
            raw[ID_LEN + 3],
        ]),
        offset,
        len,
    })
}

/// Is this the index of the pack that is `pack_len` bytes long and ends in
/// `pack_checksum`? Returns how many entries it holds, or what is wrong.
///
/// The checksums say the index is the one that was written for this pack.
/// The rest says the one that was written makes sense, so that no read has
/// to ask.
fn check_index(
    index: &[u8],
    pack_checksum: &[u8; CHECKSUM_LEN],
    pack_len: u64,
) -> std::result::Result<usize, String> {
    if index.len() < INDEX_HEADER_LEN + CHECKSUM_LEN {
        return Err("its index is cut short".to_string());
    }
    if &index[..8] != PACK_INDEX_MAGIC {
        return Err("its index has a bad file header".to_string());
    }
    let version = u16::from_le_bytes([index[8], index[9]]);
    if version != PACK_FORMAT_V1 {
        return Err(format!(
            "its index is format version {version}, which this build does not read"
        ));
    }
    let body = index.len() - CHECKSUM_LEN;
    if checksum_of(&index[..body])[..] != index[body..] {
        return Err("its index fails its checksum".to_string());
    }
    if index[10..10 + CHECKSUM_LEN] != pack_checksum[..] {
        return Err("its index was not built for its pack file".to_string());
    }
    let mut count = [0u8; 8];
    count.copy_from_slice(&index[10 + CHECKSUM_LEN..INDEX_HEADER_LEN]);
    let count = u64::from_le_bytes(count);
    if count.checked_mul(INDEX_ENTRY_LEN as u64) != Some((body - INDEX_HEADER_LEN) as u64) {
        return Err("its index does not hold the entries it declares".to_string());
    }
    let count = count as usize;
    let end = pack_len - CHECKSUM_LEN as u64;
    let mut previous: Option<ObjectId> = None;
    for i in 0..count {
        let Some(entry) = entry_at(index, i) else {
            return Err("its index names an unknown hash algorithm".to_string());
        };
        if previous.is_some_and(|previous| previous >= entry.id) {
            return Err("its index is not in id order".to_string());
        }
        let fits = entry.offset >= PACK_HEADER_LEN + RECORD_HEADER_LEN
            && entry
                .offset
                .checked_add(entry.len)
                .is_some_and(|stop| stop <= end);
        if !fits {
            return Err("its index points outside its pack file".to_string());
        }
        previous = Some(entry.id);
    }
    Ok(count)
}

/// Work out a pack's index from the pack alone.
///
/// A pack describes itself: every record says what class of object follows
/// and how long it is, the object's id is the hash of those bytes, and the
/// trailer is the hash of everything before it. So an index is never the only
/// copy of anything. This reads the whole pack, which is why it is kept for
/// the pack whose index is missing or cannot be believed — and why, unlike an
/// index, what it returns needs no checksum to be trusted: each entry's id
/// was computed from the bytes the entry points at.
///
/// The trailer has to match all the same. A pack that fails it may still
/// hold sound objects, but nobody can say which ones it has lost.
fn rebuild_index(
    file: &fs::File,
    file_len: u64,
    checksum: &[u8; CHECKSUM_LEN],
) -> std::result::Result<Vec<u8>, String> {
    let unreadable = |e: std::io::Error| format!("its pack file cannot be read: {e}");
    let end = file_len - CHECKSUM_LEN as u64;
    // Nothing else moves this handle's cursor: every other read of a pack
    // names its own offset.
    let mut reader = BufReader::with_capacity(1 << 20, file);
    reader.seek(SeekFrom::Start(0)).map_err(unreadable)?;
    let mut hasher = cavs_hash::Hasher::new();
    let mut header = [0u8; PACK_HEADER_LEN as usize];
    reader.read_exact(&mut header).map_err(unreadable)?;
    hasher.update(&header);
    let mut at = PACK_HEADER_LEN;
    let mut entries: Vec<Entry> = Vec::new();
    let mut bytes = Vec::new();
    while at < end {
        let mut record = [0u8; RECORD_HEADER_LEN as usize];
        if end - at < RECORD_HEADER_LEN {
            return Err("its pack file ends in the middle of a record".to_string());
        }
        reader.read_exact(&mut record).map_err(unreadable)?;
        let tag = u32::from_le_bytes([record[0], record[1], record[2], record[3]]);
        let mut word = [0u8; 8];
        word.copy_from_slice(&record[4..]);
        let len = u64::from_le_bytes(word);
        at += RECORD_HEADER_LEN;
        if len > end - at {
            return Err("its pack file ends in the middle of a record".to_string());
        }
        let Some(kind) = ObjectKind::from_tag(tag) else {
            return Err(format!(
                "its pack file holds an object of unknown kind {tag:#x}"
            ));
        };
        bytes.resize(len as usize, 0);
        reader.read_exact(&mut bytes).map_err(unreadable)?;
        hasher.update(&record);
        hasher.update(&bytes);
        entries.push(Entry {
            id: ObjectId::compute(kind, &bytes),
            tag,
            offset: at,
            len,
        });
        at += len;
    }
    if hasher.finalize() != *checksum {
        return Err("its pack file fails its checksum".to_string());
    }
    entries.sort_unstable_by_key(|entry| entry.id);
    entries.dedup_by_key(|entry| entry.id);
    Ok(encode_index(checksum, &entries))
}

/// How much of a pack is still wanted.
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    live_objects: u64,
    dead_objects: u64,
    /// Record bytes, headers included.
    live_bytes: u64,
    dead_bytes: u64,
}

/// One pack, open for reading.
pub(crate) struct Pack {
    name: String,
    pack_path: PathBuf,
    index_path: PathBuf,
    tombstone_path: PathBuf,
    file: fs::File,
    /// The pack's own trailer, which its index and its tombstones are bound
    /// to.
    checksum: [u8; CHECKSUM_LEN],
    file_len: u64,
    /// The index, entries in id order between its header and its trailer:
    /// the index file as read, or what that file ought to hold.
    index: Vec<u8>,
    count: usize,
    /// Why the index file was not used and the index was worked out from the
    /// pack instead. `None` when the file is there and sound.
    index_problem: Option<String>,
    /// What was removed from this pack. The one part of a pack that changes.
    tombstones: RwLock<Tombstones>,
}

impl Pack {
    fn paths(dir: &Path, name: &str) -> (PathBuf, PathBuf, PathBuf) {
        let stem = format!("pack-{name}");
        (
            dir.join(format!("{stem}.pack")),
            dir.join(format!("{stem}.idx")),
            dir.join(format!("{stem}.del")),
        )
    }

    /// Open a pack, believing its index only if the two agree. An index that
    /// is missing or cannot be believed is worked out again from the pack.
    fn open(dir: &Path, name: &str) -> std::result::Result<Pack, Unusable> {
        let because = |why: &str| Unusable::Because(why.to_string());
        let (pack_path, index_path, tombstone_path) = Pack::paths(dir, name);

        let file = match fs::File::open(&pack_path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // An index goes before its pack when a pack is retired, so
                // with neither left this was a pack on its way out. An index
                // that is still there has lost its pack.
                return Err(if index_path.exists() {
                    because("its pack file is missing")
                } else {
                    Unusable::Gone
                });
            }
            Err(e) => return Err(Unusable::Because(format!("it cannot be opened: {e}"))),
        };
        let file_len = file
            .metadata()
            .map_err(|e| Unusable::Because(format!("it cannot be read: {e}")))?
            .len();
        if file_len < PACK_HEADER_LEN + CHECKSUM_LEN as u64 {
            return Err(because("its pack file is cut short"));
        }
        let mut header = [0u8; PACK_HEADER_LEN as usize];
        let mut checksum = [0u8; CHECKSUM_LEN];
        read_exact_at(&file, &mut header, 0)
            .and_then(|()| read_exact_at(&file, &mut checksum, file_len - CHECKSUM_LEN as u64))
            .map_err(|e| Unusable::Because(format!("it cannot be read: {e}")))?;
        if &header[..8] != PACK_MAGIC {
            return Err(because("its pack file has a bad file header"));
        }
        let version = u16::from_le_bytes([header[8], header[9]]);
        if version != PACK_FORMAT_V1 {
            return Err(Unusable::Because(format!(
                "it is format version {version}, which this build does not read"
            )));
        }

        let on_disk = match fs::read(&index_path) {
            Ok(index) => check_index(&index, &checksum, file_len).map(|count| (index, count)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err("its index is missing".to_string())
            }
            Err(e) => Err(format!("its index cannot be read: {e}")),
        };
        let (index, count, index_problem) = match on_disk {
            Ok((index, count)) => (index, count, None),
            Err(problem) => {
                let index = rebuild_index(&file, file_len, &checksum)
                    .map_err(|why| Unusable::Damaged(format!("{problem}, and {why}")))?;
                let count = (index.len() - INDEX_HEADER_LEN - CHECKSUM_LEN) / INDEX_ENTRY_LEN;
                (index, count, Some(problem))
            }
        };

        let tombstones = read_tombstones(&tombstone_path, &checksum)
            .map_err(|e| Unusable::Because(format!("its tombstones cannot be read: {e}")))?;
        Ok(Pack {
            name: name.to_string(),
            pack_path,
            index_path,
            tombstone_path,
            file,
            checksum,
            file_len,
            index,
            count,
            index_problem,
            tombstones: RwLock::new(tombstones),
        })
    }

    fn entry(&self, i: usize) -> Option<Entry> {
        entry_at(&self.index, i)
    }

    /// Every entry, in id order. `open` has already read each one once, so
    /// none of them can fail to parse here.
    fn entries(&self) -> impl Iterator<Item = Entry> + '_ {
        (0..self.count).filter_map(|i| self.entry(i))
    }

    /// Where `id` is in this pack, buried or not.
    fn find(&self, id: &ObjectId) -> Option<Entry> {
        let key = id_bytes(id);
        let (mut low, mut high) = (0usize, self.count);
        while low < high {
            let middle = low + (high - low) / 2;
            let at = INDEX_HEADER_LEN + middle * INDEX_ENTRY_LEN;
            match self.index[at..at + ID_LEN].cmp(&key[..]) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return self.entry(middle),
            }
        }
        None
    }

    fn is_buried(&self, id: &ObjectId) -> bool {
        self.tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .ids
            .contains(id)
    }

    /// Where `id` is in this pack, unless it was removed from it.
    fn find_live(&self, id: &ObjectId) -> Option<Entry> {
        self.find(id).filter(|_| !self.is_buried(id))
    }

    /// Read one object out of the pack and check it against its id.
    fn read(&self, entry: &Entry) -> Result<StoredObject> {
        let kind = ObjectKind::from_tag(entry.tag).ok_or(ObjectError::UnknownKind(entry.tag))?;
        let mut bytes = vec![0u8; entry.len as usize];
        read_exact_at(&self.file, &mut bytes, entry.offset)
            .map_err(io_err("read packed object"))?;
        let actual = ObjectId::compute(kind, &bytes);
        if actual != entry.id {
            return Err(ObjectError::IdMismatch {
                expected: entry.id.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(StoredObject {
            id: entry.id,
            kind,
            bytes,
        })
    }

    /// What the graph needs to know about one object. A payload object is
    /// answered from the index alone.
    fn node(&self, entry: &Entry, limits: DecodeLimits) -> Result<ObjectNode> {
        let kind = ObjectKind::from_tag(entry.tag).ok_or(ObjectError::UnknownKind(entry.tag))?;
        let dependencies = if kind.is_payload() {
            Vec::new()
        } else {
            let mut bytes = vec![0u8; entry.len as usize];
            read_exact_at(&self.file, &mut bytes, entry.offset)
                .map_err(io_err("read packed object"))?;
            ObjectEnvelope::decode(kind, &bytes, limits)?.dependencies
        };
        Ok(ObjectNode {
            id: entry.id,
            kind,
            stored_len: entry.len,
            dependencies,
        })
    }

    /// When the pack was written. Asked of the open file, so the answer
    /// outlives the pack's name.
    fn written_at(&self) -> Option<SystemTime> {
        self.file.metadata().ok()?.modified().ok()
    }

    /// Record that `id` is no longer in this pack. Returns whether it was.
    fn bury(&self, id: &ObjectId, sync: bool) -> Result<bool> {
        if self.find(id).is_none() {
            return Ok(false);
        }
        // Held across the append: a scan that re-read the file in between
        // would otherwise put back a set without this id in it.
        let mut tombstones = self.tombstones.write().unwrap_or_else(|e| e.into_inner());
        if tombstones.ids.contains(id) {
            return Ok(false);
        }
        let (mut file, end) =
            open_tombstones(&self.tombstone_path).map_err(io_err("open pack tombstones"))?;
        file.write_all(&tombstone_record(&self.checksum, id))
            .map_err(io_err("write pack tombstone"))?;
        if sync {
            file.sync_all().map_err(io_err("sync pack tombstones"))?;
        }
        tombstones.ids.insert(*id);
        tombstones.file_len = end + TOMBSTONE_LEN as u64;
        Ok(true)
    }

    /// Read the tombstones again: another handle may have added some, or a
    /// pack published under this name may have taken them all away.
    fn reload_tombstones(&self) -> Result<()> {
        let mut tombstones = self.tombstones.write().unwrap_or_else(|e| e.into_inner());
        *tombstones = read_tombstones(&self.tombstone_path, &self.checksum)
            .map_err(io_err("read pack tombstones"))?;
        Ok(())
    }

    /// Read the tombstones again if the file is not the length it was.
    fn refresh_tombstones(&self) -> Result<()> {
        let file_len = match fs::metadata(&self.tombstone_path) {
            Ok(metadata) => metadata.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(io_err("stat pack tombstones")(e)),
        };
        let loaded = self
            .tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .file_len;
        if file_len != loaded {
            self.reload_tombstones()?;
        }
        Ok(())
    }

    fn usage(&self) -> Usage {
        let tombstones = self.tombstones.read().unwrap_or_else(|e| e.into_inner());
        let mut usage = Usage::default();
        for entry in self.entries() {
            if tombstones.ids.contains(&entry.id) {
                usage.dead_objects += 1;
                usage.dead_bytes += entry.record_len();
            } else {
                usage.live_objects += 1;
                usage.live_bytes += entry.record_len();
            }
        }
        usage
    }
}

/// Open a tombstone file to add one record at its end.
///
/// A crash can leave part of a record there. It is cut off first, so the
/// records that follow stay aligned with the ones before. On Windows the file
/// is opened for writing and the cursor put at the end, because a handle
/// opened with `append(true)` cannot be synced there. Returns the file and
/// where its whole records end.
fn open_tombstones(path: &Path) -> std::io::Result<(fs::File, u64)> {
    #[cfg(windows)]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    #[cfg(not(windows))]
    let file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let whole = len - len % TOMBSTONE_LEN as u64;
    if whole != len {
        file.set_len(whole)?;
    }
    #[cfg(windows)]
    {
        use std::io::Seek as _;
        file.seek(std::io::SeekFrom::End(0))?;
    }
    Ok((file, whole))
}

/// The packs a handle is reading from, as of one scan of the directory.
pub(crate) struct PackSet {
    loaded: bool,
    /// When the scan started, on the handle's own clock.
    began: u64,
    /// In name order, so two packs holding one object are always asked in
    /// the same order.
    packs: Vec<Arc<Pack>>,
    /// The directory's timestamp just before it was listed, or `None` when
    /// there was no directory.
    directory_mtime: Option<SystemTime>,
    scanned_at: SystemTime,
    /// Every pack file the directory held, indexes, packs and tombstones.
    listing: BTreeSet<String>,
    ignored: Vec<Ignored>,
}

/// A pack that is in the directory and is not being read.
#[derive(Clone)]
struct Ignored {
    name: String,
    why: String,
    /// When the whole pack was read to reach that verdict, if it was, and
    /// what its files looked like then.
    verified: Option<(Instant, FileStamps)>,
}

/// The size and timestamp of a pack file and of its index, as a cheap way to
/// tell that neither has been replaced.
type FileStamps = [Option<(u64, Option<SystemTime>)>; 2];

fn file_stamps(directory: &Path, name: &str) -> FileStamps {
    let (pack, index, _) = Pack::paths(directory, name);
    [pack, index].map(|path| {
        let metadata = fs::metadata(path).ok()?;
        Some((metadata.len(), metadata.modified().ok()))
    })
}

impl PackSet {
    /// A handle that has not looked at its packs yet.
    pub(crate) fn unloaded() -> PackSet {
        PackSet {
            loaded: false,
            began: 0,
            packs: Vec::new(),
            directory_mtime: None,
            scanned_at: SystemTime::UNIX_EPOCH,
            listing: BTreeSet::new(),
            ignored: Vec::new(),
        }
    }

    /// Packs that are in the directory and are not being read, by file name,
    /// with the reason.
    pub(crate) fn ignored(&self) -> Vec<(String, String)> {
        self.ignored
            .iter()
            .map(|ignored| (format!("pack-{}.pack", ignored.name), ignored.why.clone()))
            .collect()
    }

    /// The error for a question this view cannot answer: a pack it is not
    /// reading may hold what was asked for.
    fn unreadable(&self) -> Option<ObjectError> {
        let first = self.ignored.first()?;
        let others = match self.ignored.len() - 1 {
            0 => String::new(),
            more => format!(" ({more} more of the store's packs cannot be read either)"),
        };
        Some(ObjectError::UnreadablePack {
            pack: format!("pack-{}.pack", first.name),
            reason: format!("{}{others}", first.why),
        })
    }

    /// Was this scan made too soon after the directory last changed for the
    /// directory's timestamp to prove it has not changed again?
    fn unsettled(&self) -> bool {
        self.directory_mtime.is_some_and(|changed| {
            let whole_second = changed
                .duration_since(SystemTime::UNIX_EPOCH)
                .is_ok_and(|since| since.subsec_nanos() == 0);
            let tick = if whole_second {
                UNSETTLED_COARSE
            } else {
                UNSETTLED_FINE
            };
            changed
                .checked_add(tick)
                .is_none_or(|settled| self.scanned_at < settled)
        })
    }

    fn holds(&self, id: &ObjectId) -> bool {
        self.packs.iter().any(|pack| pack.find_live(id).is_some())
    }

    /// Read an object from whichever pack holds a copy that verifies. A
    /// damaged copy is an error only when there is no sound one behind it.
    fn read(&self, id: &ObjectId) -> Result<Option<StoredObject>> {
        let mut failure = None;
        for pack in &self.packs {
            let Some(entry) = pack.find_live(id) else {
                continue;
            };
            match pack.read(&entry) {
                Ok(object) => return Ok(Some(object)),
                Err(e) => failure = failure.or(Some(e)),
            }
        }
        failure.map_or(Ok(None), Err)
    }

    fn node(&self, id: &ObjectId, limits: DecodeLimits) -> Result<Option<ObjectNode>> {
        let mut failure = None;
        for pack in &self.packs {
            let Some(entry) = pack.find_live(id) else {
                continue;
            };
            match pack.node(&entry, limits) {
                Ok(node) => return Ok(Some(node)),
                Err(e) => failure = failure.or(Some(e)),
            }
        }
        failure.map_or(Ok(None), Err)
    }

    /// The newest pack holding `id`, by when it was written. `Some(None)` is
    /// a pack that holds it on a platform that keeps no timestamps.
    fn written_at(&self, id: &ObjectId) -> Option<Option<SystemTime>> {
        let mut found = None;
        for pack in &self.packs {
            if pack.find_live(id).is_some() {
                let written = pack.written_at();
                found = Some(match found {
                    Some(Some(newest)) if Some(newest) > written => Some(newest),
                    _ => written,
                });
            }
        }
        found
    }
}

/// How to run a repack.
#[derive(Debug, Clone)]
pub struct RepackOptions {
    /// Only loose objects written at least this long ago are packed. An
    /// object about to be removed again is cheaper to remove as a file than
    /// as a tombstone, so a store that collects garbage does well to leave
    /// its youngest objects loose.
    pub min_age: Duration,
    /// A pack that has reached this size is closed and another started.
    pub max_pack_bytes: u64,
    /// Report what would happen and change nothing.
    pub dry_run: bool,
    /// Files a crashed writer left behind are deleted once they are this
    /// old. It has to be longer than any write takes: a temporary file that
    /// young may be one a writer is still filling.
    pub leftover_grace: Duration,
}

impl Default for RepackOptions {
    fn default() -> Self {
        RepackOptions {
            min_age: Duration::ZERO,
            max_pack_bytes: 256 * 1024 * 1024,
            dry_run: false,
            leftover_grace: Duration::from_secs(60 * 60),
        }
    }
}

impl RepackOptions {
    pub fn dry_run() -> Self {
        RepackOptions {
            dry_run: true,
            ..Default::default()
        }
    }

    pub fn with_min_age(mut self, min_age: Duration) -> Self {
        self.min_age = min_age;
        self
    }

    pub fn with_max_pack_bytes(mut self, max_pack_bytes: u64) -> Self {
        self.max_pack_bytes = max_pack_bytes;
        self
    }

    pub fn with_leftover_grace(mut self, leftover_grace: Duration) -> Self {
        self.leftover_grace = leftover_grace;
        self
    }
}

/// Why a repack left a loose object where it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepackSkip {
    /// The loose file does not read back as the object it is named for, and
    /// no pack holds a sound copy. It was not packed: a pack must never give
    /// damage a fresh checksum.
    Damaged(String),
    /// The object is already in a pack, but that copy does not verify, so
    /// the loose one is the only sound copy and stays.
    PackedCopyDamaged(String),
    /// The object was stored again while the repack ran. It is in a pack
    /// now, and its loose file stays to carry the fresh timestamp.
    StoredAgain,
}

impl std::fmt::Display for RepackSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepackSkip::Damaged(why) => write!(f, "the loose object is damaged: {why}"),
            RepackSkip::PackedCopyDamaged(why) => {
                write!(f, "the packed copy is damaged: {why}")
            }
            RepackSkip::StoredAgain => f.write_str("stored again during the repack"),
        }
    }
}

/// What a repack did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepackReport {
    pub dry_run: bool,
    /// Objects written into new packs.
    pub objects_packed: u64,
    /// How many of those were in a pack already and had been stored again
    /// since. The older copy is buried, for the next compaction to drop.
    pub objects_repacked: u64,
    /// Their canonical bytes.
    pub bytes_packed: u64,
    pub packs_written: u64,
    /// Loose files deleted: the ones just packed, and the ones a pack
    /// already answered for.
    pub loose_removed: u64,
    /// How many of those were deleted without being packed, because a pack
    /// at least as young already held the object.
    pub duplicates_removed: u64,
    /// How many were deleted because they did not read back and a pack held
    /// the object, sound: what a second write of a packed object leaves when
    /// the power goes before it is flushed.
    pub damaged_removed: u64,
    /// Loose objects younger than `min_age`, left alone.
    pub too_young: u64,
    /// Loose objects that were not removed, and why.
    pub skipped: Vec<(ObjectId, RepackSkip)>,
    /// Files left by a crashed writer that were deleted.
    pub leftovers_removed: u64,
    /// Packs whose index file was missing or damaged and was written again
    /// from the pack.
    pub indexes_rebuilt: u64,
}

/// How to run a compaction.
#[derive(Debug, Clone)]
pub struct CompactOptions {
    /// A pack is rewritten once this share of its bytes belongs to removed
    /// objects.
    pub min_dead_ratio: f64,
    /// Rewrite every pack, whatever is in it.
    pub force: bool,
    /// Packs smaller than this are folded together. Zero folds none.
    pub small_pack_bytes: u64,
    /// A pack that has reached this size is closed and another started.
    pub max_pack_bytes: u64,
    /// Report what would happen and change nothing.
    pub dry_run: bool,
    /// As [`RepackOptions::leftover_grace`].
    pub leftover_grace: Duration,
}

impl Default for CompactOptions {
    fn default() -> Self {
        CompactOptions {
            min_dead_ratio: 0.3,
            force: false,
            small_pack_bytes: 0,
            max_pack_bytes: 256 * 1024 * 1024,
            dry_run: false,
            leftover_grace: Duration::from_secs(60 * 60),
        }
    }
}

impl CompactOptions {
    pub fn dry_run() -> Self {
        CompactOptions {
            dry_run: true,
            ..Default::default()
        }
    }

    pub fn forced() -> Self {
        CompactOptions {
            force: true,
            ..Default::default()
        }
    }

    pub fn with_min_dead_ratio(mut self, min_dead_ratio: f64) -> Self {
        self.min_dead_ratio = min_dead_ratio;
        self
    }

    pub fn folding_packs_under(mut self, small_pack_bytes: u64) -> Self {
        self.small_pack_bytes = small_pack_bytes;
        self
    }

    pub fn with_max_pack_bytes(mut self, max_pack_bytes: u64) -> Self {
        self.max_pack_bytes = max_pack_bytes;
        self
    }

    pub fn with_leftover_grace(mut self, leftover_grace: Duration) -> Self {
        self.leftover_grace = leftover_grace;
        self
    }
}

/// What a compaction did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactReport {
    pub dry_run: bool,
    /// Packs that were chosen and are gone.
    pub packs_rewritten: u64,
    /// Packs written in their place. Fewer, when small packs were folded;
    /// none, when everything in the chosen packs had been removed.
    pub packs_written: u64,
    /// Objects carried over.
    pub objects_kept: u64,
    /// Removed objects whose bytes were dropped.
    pub objects_dropped: u64,
    /// Bytes the chosen packs no longer take up: removed objects, and second
    /// copies of an object two of them held.
    pub bytes_reclaimed: u64,
    /// Objects still wanted that do not read back from any chosen pack. A
    /// pack holding one is left exactly as it is.
    pub damaged: Vec<(ObjectId, String)>,
    /// Files left by a crashed writer that were deleted.
    pub leftovers_removed: u64,
    /// Packs whose index file was missing or damaged and was written again
    /// from the pack.
    pub indexes_rebuilt: u64,
}

/// How to run an unpack.
#[derive(Debug, Clone, Default)]
pub struct UnpackOptions {
    /// Report what would happen and change nothing.
    pub dry_run: bool,
}

impl UnpackOptions {
    pub fn dry_run() -> Self {
        UnpackOptions { dry_run: true }
    }
}

/// What an unpack did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnpackReport {
    pub dry_run: bool,
    /// Objects written out as loose files.
    pub objects_unpacked: u64,
    /// Their canonical bytes.
    pub bytes_unpacked: u64,
    /// Packed objects that had a sound loose copy already.
    pub objects_already_loose: u64,
    /// Packs deleted.
    pub packs_removed: u64,
    /// Objects that do not read back from any pack. A pack holding one is
    /// left exactly as it is.
    pub damaged: Vec<(ObjectId, String)>,
    /// The store's format afterwards: 1 once no pack is left.
    pub format: u16,
}

/// What a store's objects are kept in.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackStats {
    pub packs: u64,
    /// Objects readable from a pack. One held by two packs counts twice.
    pub packed_objects: u64,
    pub loose_objects: u64,
    /// Size of the pack files.
    pub pack_bytes: u64,
    /// Removed objects whose bytes are still in a pack.
    pub tombstoned_objects: u64,
    /// What those take up, record headers included.
    pub tombstoned_bytes: u64,
    /// Packs in the directory that are not being read, by file name, with
    /// the reason. While there are any, an object the store does not find is
    /// an error and not an absence, and nothing can be deleted.
    pub ignored_packs: Vec<(String, String)>,
    /// Packs that are being read from an index worked out from the pack,
    /// because the index file is missing or damaged, with what is wrong with
    /// it. Nothing is lost; the next repack or compaction writes the file
    /// again.
    pub packs_without_index: Vec<(String, String)>,
}

/// A file that is deleted unless it was given its real name first.
struct Temporary(PathBuf);

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// A pack being written.
struct PackWriter {
    pack: Temporary,
    index: Temporary,
    out: BufWriter<fs::File>,
    /// Over every byte so far. The trailer is this, finished.
    hasher: cavs_hash::Hasher,
    written: u64,
    entries: Vec<Entry>,
    /// When the most recently stored object in the pack was stored.
    youngest: Option<SystemTime>,
}

/// A pack that is complete on disk and has no name yet.
struct SealedPack {
    name: String,
    pack: Temporary,
    index: Temporary,
    /// When the most recently stored object in the pack was stored.
    youngest: Option<SystemTime>,
}

impl PackWriter {
    fn create(temporary_directory: &Path) -> Result<PackWriter> {
        let stem = format!("pack-{}", writer_suffix());
        let pack = Temporary(temporary_directory.join(format!("{stem}.pack")));
        let index = Temporary(temporary_directory.join(format!("{stem}.idx")));
        let file = fs::File::create(&pack.0).map_err(io_err("create temporary pack"))?;
        let mut writer = PackWriter {
            pack,
            index,
            out: BufWriter::with_capacity(1 << 20, file),
            hasher: cavs_hash::Hasher::new(),
            written: 0,
            entries: Vec::new(),
            youngest: None,
        };
        writer.write(PACK_MAGIC)?;
        writer.write(&PACK_FORMAT_V1.to_le_bytes())?;
        Ok(writer)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).map_err(io_err("write pack"))?;
        self.hasher.update(bytes);
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Append one object, last stored at `stored`. The caller adds them in
    /// id order.
    fn add(
        &mut self,
        id: ObjectId,
        kind: ObjectKind,
        bytes: &[u8],
        stored: SystemTime,
    ) -> Result<()> {
        self.youngest = self.youngest.max(Some(stored));
        self.write(&kind.tag().to_le_bytes())?;
        self.write(&(bytes.len() as u64).to_le_bytes())?;
        self.entries.push(Entry {
            id,
            tag: kind.tag(),
            offset: self.written,
            len: bytes.len() as u64,
        });
        self.write(bytes)
    }

    /// Finish the pack and write its index, both still under temporary
    /// names, both on the platter. Always: whoever asked for this pack is
    /// going to delete what it replaces, and a store that does not sync its
    /// objects has not thereby agreed to lose the ones it already had.
    fn seal(mut self) -> Result<SealedPack> {
        let checksum = self.hasher.finalize();
        self.out
            .write_all(&checksum)
            .map_err(io_err("write pack"))?;
        let file = self
            .out
            .into_inner()
            .map_err(|e| io_err("write pack")(e.into_error()))?;
        sync_file(&file, "sync pack")?;
        drop(file);

        // The name is the hash of the whole file, trailer included, and the
        // running hash has already seen everything before the trailer.
        self.hasher.update(&checksum);
        let name = cavs_hash::to_hex(&self.hasher.finalize())[..32].to_string();

        self.entries.sort_unstable_by_key(|entry| entry.id);
        write_index(&self.index.0, &encode_index(&checksum, &self.entries))?;
        Ok(SealedPack {
            name,
            pack: self.pack,
            index: self.index,
            youngest: self.youngest,
        })
    }
}

/// Write an index under a temporary name, and force it down.
fn write_index(temporary: &Path, index: &[u8]) -> Result<()> {
    let mut file = fs::File::create(temporary).map_err(io_err("create temporary pack index"))?;
    file.write_all(index).map_err(io_err("write pack index"))?;
    sync_file(&file, "sync pack index")
}

/// Give a finished file its real name.
///
/// Where the name is taken and cannot be replaced — Windows refuses while
/// another program holds the old file open — the file already there is
/// accepted if it ends in the same checksum: both formats end in a hash of
/// everything before it, so the same ending is the same file.
fn place(temporary: &Path, destination: &Path, what: &'static str) -> Result<()> {
    let Err(e) = fs::rename(temporary, destination) else {
        return Ok(());
    };
    let ending = |path: &Path| -> Option<Vec<u8>> {
        let raw = fs::read(path).ok()?;
        (raw.len() >= CHECKSUM_LEN).then(|| raw[raw.len() - CHECKSUM_LEN..].to_vec())
    };
    match (ending(temporary), ending(destination)) {
        (Some(new), Some(old)) if new == old => Ok(()),
        _ => Err(io_err(what)(e)),
    }
}

/// The 32 hex characters between `pack-` and `suffix` in a file name.
fn pack_name<'a>(file_name: &'a str, suffix: &str) -> Option<&'a str> {
    let name = file_name.strip_prefix("pack-")?.strip_suffix(suffix)?;
    (name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())).then_some(name)
}

/// The name of every pack file in a directory: indexes, packs, tombstones.
fn pack_listing(directory: &Path) -> Result<BTreeSet<String>> {
    let listing = match fs::read_dir(directory) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(io_err("scan the packs directory")(e)),
    };
    let mut names = BTreeSet::new();
    for entry in listing {
        let entry = entry.map_err(io_err("scan the packs directory"))?;
        let file_name = entry.file_name().to_string_lossy().to_string();
        if file_name.starts_with("pack-") {
            names.insert(file_name);
        }
    }
    Ok(names)
}

fn directory_mtime(directory: &Path) -> Result<Option<SystemTime>> {
    match fs::metadata(directory) {
        Ok(metadata) => Ok(metadata.modified().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err("stat the packs directory")(e)),
    }
}

impl FsObjectStore {
    fn packs_directory(&self) -> PathBuf {
        self.root.join("packs")
    }

    fn syncs(&self) -> bool {
        self.durability != Durability::Never
    }

    fn current_packs(&self) -> Arc<PackSet> {
        self.packs.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn scan_lock(&self) -> MutexGuard<'_, ()> {
        self.rescan.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The packs as this handle last saw them, reading the directory if it
    /// never has.
    pub(crate) fn packs_cached(&self) -> Result<Arc<PackSet>> {
        let current = self.current_packs();
        if current.loaded {
            return Ok(current);
        }
        let scanning = self.scan_lock();
        let current = self.current_packs();
        if current.loaded {
            return Ok(current);
        }
        self.scan_packs(&scanning, &[])
    }

    /// The packs as they are, for a caller about to change them.
    fn packs_now(&self) -> Result<Arc<PackSet>> {
        let packs = self.packs_cached()?;
        Ok(self.packs_after_miss(&packs)?.unwrap_or(packs))
    }

    /// The packs as they are and what has been removed from each, for a
    /// caller about to say what the store holds. A removal made through
    /// another handle adds a line to a file and changes nothing about the
    /// directory, so each tombstone file is looked at as well. A read of one
    /// object does not go that far: until this handle lists the store or
    /// sees the directory change, it may still serve an object another
    /// handle has removed.
    fn packs_for_listing(&self) -> Result<Arc<PackSet>> {
        let packs = self.packs_now()?;
        for pack in &packs.packs {
            pack.refresh_tombstones()?;
        }
        Ok(packs)
    }

    /// Called when `seen` did not have what was asked of it: is there a
    /// newer view worth asking?
    ///
    /// Another handle on the same store may have repacked or compacted since
    /// `seen` was read, and the only trace that leaves here is the packs
    /// directory's timestamp. A miss costs one `stat` to find out.
    fn packs_after_miss(&self, seen: &Arc<PackSet>) -> Result<Option<Arc<PackSet>>> {
        let asked = self.scan_clock.fetch_add(1, Ordering::SeqCst) + 1;
        let directory = self.packs_directory();
        // A pack that could not be read is tried again every time it might
        // have held the answer: the reason may have been a passing one — too
        // many open files, a permission since restored — and "not found"
        // would be a lie for as long as it was believed.
        let unchanged = seen.ignored.is_empty()
            && directory_mtime(&directory)? == seen.directory_mtime
            // Too soon after a change for the timestamp to rule out another:
            // the names in the directory are compared instead. A pack that
            // came or went, or tombstones that were cleared, show there.
            && (!seen.unsettled() || pack_listing(&directory)? == seen.listing);
        if unchanged {
            let current = self.current_packs();
            return Ok((current.began != seen.began).then_some(current));
        }
        let scanning = self.scan_lock();
        // A scan that began after this miss has already seen whatever the
        // miss was about. One that began before it has not, however recently
        // it finished.
        let current = self.current_packs();
        if current.began > asked {
            return Ok(Some(current));
        }
        self.scan_packs(&scanning, &[]).map(Some)
    }

    /// Read the packs directory and make the result this handle's view.
    ///
    /// A pack already open is kept, not opened again: its name is the hash
    /// of its content, so the same name is the same pack. `republished`
    /// names the exceptions, packs just written over, whose old handle may
    /// be on a damaged file the new one replaced.
    fn scan_packs(
        &self,
        _scanning: &MutexGuard<'_, ()>,
        republished: &[String],
    ) -> Result<Arc<PackSet>> {
        let began = self.scan_clock.fetch_add(1, Ordering::SeqCst) + 1;
        let previous = self.current_packs();
        let directory = self.packs_directory();
        let mut attempt = 0;
        let set = loop {
            attempt += 1;
            let last = attempt == SCAN_ATTEMPTS;
            let before = directory_mtime(&directory)?;
            let mut view = PackSet {
                loaded: true,
                began,
                packs: Vec::new(),
                directory_mtime: before,
                scanned_at: SystemTime::now(),
                listing: pack_listing(&directory)?,
                ignored: Vec::new(),
            };
            // A listing taken while another handle was moving packs about can
            // miss both the old and the new. The timestamp says whether one
            // was — unless the directory changed so recently that a second
            // change would not show in it, and then the listing is taken
            // twice and has to agree with itself.
            if !last
                && (directory_mtime(&directory)? != before
                    || (view.unsettled() && pack_listing(&directory)? != view.listing))
            {
                continue;
            }
            // A pack is looked for by its pack file as much as by its index:
            // one that has lost its index is still a pack, and still holds
            // what it held.
            let names: BTreeSet<String> = view
                .listing
                .iter()
                .filter_map(|file_name| {
                    pack_name(file_name, ".idx").or_else(|| pack_name(file_name, ".pack"))
                })
                .map(str::to_string)
                .collect();
            let mut vanished = false;
            for name in names {
                let fresh = republished.contains(&name);
                let kept = previous
                    .packs
                    .iter()
                    .find(|pack| pack.name == name)
                    .filter(|_| !fresh);
                if let Some(pack) = kept {
                    match pack.reload_tombstones() {
                        Ok(()) => view.packs.push(pack.clone()),
                        Err(e) => view.ignored.push(Ignored {
                            name,
                            why: format!("its tombstones cannot be read: {e}"),
                            verified: None,
                        }),
                    }
                    continue;
                }
                // Found damaged a moment ago by reading all of it, and
                // neither file has been touched since: not worth reading all
                // of it again for every object it does not have.
                let stamps = file_stamps(&directory, &name);
                let settled = previous.ignored.iter().find(|ignored| {
                    ignored.name == name
                        && !fresh
                        && ignored.verified.as_ref().is_some_and(|(at, seen)| {
                            at.elapsed() < REVERIFY_AFTER && *seen == stamps
                        })
                });
                if let Some(ignored) = settled {
                    view.ignored.push(ignored.clone());
                    continue;
                }
                match Pack::open(&directory, &name) {
                    Ok(pack) => view.packs.push(Arc::new(pack)),
                    // Retired since it was listed, so whatever replaced it
                    // may have arrived since then too.
                    Err(Unusable::Gone) => vanished = true,
                    Err(Unusable::Because(why)) => view.ignored.push(Ignored {
                        name,
                        why,
                        verified: None,
                    }),
                    Err(Unusable::Damaged(why)) => view.ignored.push(Ignored {
                        name,
                        why,
                        verified: Some((Instant::now(), stamps)),
                    }),
                }
            }
            // After the last attempt the view is used as it is, and the
            // timestamp recorded with it sends the next miss back here.
            if last || !vanished {
                break view;
            }
        };
        let set = Arc::new(set);
        *self.packs.write().unwrap_or_else(|e| e.into_inner()) = set.clone();
        Ok(set)
    }

    /// Ask the packs a question, and ask once more against a fresh view if
    /// the answer was no and the directory has changed.
    ///
    /// "No" is only an answer when every pack in the directory was asked.
    /// While one of them cannot be read the object may be in it, and saying
    /// it is not in the store would send a caller off to act on that — a
    /// collection, to delete everything the missing object referred to.
    fn in_packs<T>(&self, look: impl Fn(&PackSet) -> Result<Option<T>>) -> Result<Option<T>> {
        let packs = self.packs_cached()?;
        let first = look(&packs);
        if let Ok(Some(found)) = first {
            return Ok(Some(found));
        }
        let (packs, answer) = match self.packs_after_miss(&packs)? {
            Some(fresh) => {
                let again = look(&fresh);
                (fresh, again)
            }
            None => (packs, first),
        };
        match (answer, packs.unreadable()) {
            (Ok(None), Some(unreadable)) => Err(unreadable),
            (answer, _) => answer,
        }
    }

    /// The packs as they are, for a caller about to delete something — or an
    /// error if any of them cannot be read.
    ///
    /// Deleting is safe only against everything the store holds. A pack that
    /// cannot be read may hold the one reference that keeps an object alive,
    /// or the only sound copy of one about to be dropped as a duplicate.
    pub(crate) fn sound_packs(&self) -> Result<Arc<PackSet>> {
        let packs = self.packs_now()?;
        match packs.unreadable() {
            Some(unreadable) => Err(unreadable),
            None => Ok(packs),
        }
    }

    /// As [`FsObjectStore::sound_packs`], reading the directory whatever its
    /// timestamp says. For the start of a repack, a compaction or a
    /// collection.
    pub(crate) fn sound_packs_read_afresh(&self) -> Result<Arc<PackSet>> {
        let packs = {
            let scanning = self.scan_lock();
            self.scan_packs(&scanning, &[])?
        };
        match packs.unreadable() {
            Some(unreadable) => Err(unreadable),
            None => Ok(packs),
        }
    }

    /// Write the index file of every pack that is being read without one.
    /// Returns how many were written.
    ///
    /// A pack whose index is missing or damaged is read all the same, from
    /// an index worked out by reading the whole pack — once for every handle
    /// that opens the store. This puts the file back so the next one does
    /// not have to.
    fn write_missing_indexes(&self, packs: &PackSet) -> Result<u64> {
        let missing: Vec<&Arc<Pack>> = packs
            .packs
            .iter()
            .filter(|pack| pack.index_problem.is_some())
            .collect();
        if missing.is_empty() {
            return Ok(0);
        }
        let scanning = self.scan_lock();
        let mut names = Vec::with_capacity(missing.len());
        for pack in missing {
            let temporary = Temporary(
                self.root
                    .join("tmp")
                    .join(format!("pack-{}.idx", writer_suffix())),
            );
            write_index(&temporary.0, &pack.index)?;
            place(&temporary.0, &pack.index_path, "publish pack index")?;
            names.push(pack.name.clone());
        }
        sync_directory_strictly(&self.packs_directory())?;
        self.scan_packs(&scanning, &names)?;
        Ok(names.len() as u64)
    }

    pub(crate) fn has_packed(&self, id: &ObjectId) -> Result<bool> {
        Ok(self
            .in_packs(|packs| Ok(packs.holds(id).then_some(())))?
            .is_some())
    }

    pub(crate) fn read_packed(&self, id: &ObjectId) -> Result<Option<StoredObject>> {
        self.in_packs(|packs| packs.read(id))
    }

    pub(crate) fn lookup_packed(&self, id: &ObjectId) -> Result<Option<ObjectNode>> {
        self.in_packs(|packs| packs.node(id, self.limits))
    }

    /// What the packs this handle has already read say about an object,
    /// without looking for new ones.
    pub(crate) fn packed_node_if_known(&self, id: &ObjectId) -> Option<ObjectNode> {
        self.packs_cached().ok()?.node(id, self.limits).ok()?
    }

    pub(crate) fn packed_written_at(&self, id: &ObjectId) -> Result<Option<SystemTime>> {
        Ok(self
            .in_packs(|packs| Ok(packs.written_at(id)))?
            .unwrap_or(None))
    }

    /// Add every object readable from a pack to `out`. Returns the packs
    /// that were not read, by file name, with the reason: the list is only
    /// the whole store when there are none.
    pub(crate) fn packed_ids(&self, out: &mut BTreeSet<ObjectId>) -> Result<UnreadPacks> {
        let packs = self.packs_for_listing()?;
        for pack in &packs.packs {
            let tombstones = pack.tombstones.read().unwrap_or_else(|e| e.into_inner());
            out.extend(
                pack.entries()
                    .map(|entry| entry.id)
                    .filter(|id| !tombstones.ids.contains(id)),
            );
        }
        Ok(packs.ignored())
    }

    /// Bury `id` in every pack that holds it. Returns whether any did. The
    /// caller holds the maintenance guard.
    pub(crate) fn tombstone_packed(&self, id: &ObjectId) -> Result<bool> {
        let mut buried = false;
        for pack in &self.sound_packs()?.packs {
            buried |= self.bury(pack, id)?;
        }
        Ok(buried)
    }

    /// Bury `id` in one pack, as durably as this store does anything.
    fn bury(&self, pack: &Pack, id: &ObjectId) -> Result<bool> {
        let buried = pack.bury(id, self.durability == Durability::PerObject)?;
        if buried && self.durability == Durability::OnFlush {
            self.removals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(pack.tombstone_path.clone());
        }
        Ok(buried)
    }

    /// Make every tombstone written since the last flush durable.
    pub(crate) fn sync_removals(&self) -> Result<()> {
        let removals = {
            let mut guard = self.removals.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if removals.is_empty() || !self.syncs() {
            return Ok(());
        }
        for path in &removals {
            // Write access, as for an object: Windows will not sync a handle
            // opened for reading.
            match fs::OpenOptions::new()
                .read(true)
                .write(cfg!(windows))
                .open(path)
            {
                Ok(file) => file.sync_all().map_err(io_err("sync pack tombstones"))?,
                // The pack was compacted or published again since, and its
                // tombstones went with it.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("open pack tombstones for sync")(e)),
            }
        }
        sync_directory(&self.packs_directory());
        Ok(())
    }

    /// What this store's objects are kept in.
    pub fn pack_stats(&self) -> Result<PackStats> {
        let packs = self.packs_for_listing()?;
        let mut stats = PackStats {
            packs: packs.packs.len() as u64,
            ignored_packs: packs.ignored(),
            packs_without_index: packs
                .packs
                .iter()
                .filter_map(|pack| {
                    let problem = pack.index_problem.clone()?;
                    Some((format!("pack-{}.pack", pack.name), problem))
                })
                .collect(),
            ..Default::default()
        };
        for pack in &packs.packs {
            let usage = pack.usage();
            stats.packed_objects += usage.live_objects;
            stats.pack_bytes += pack.file_len;
            stats.tombstoned_objects += usage.dead_objects;
            stats.tombstoned_bytes += usage.dead_bytes;
        }
        self.for_each_loose(|_, _| {
            stats.loose_objects += 1;
            Ok(())
        })?;
        Ok(stats)
    }

    /// Move loose objects into packs.
    ///
    /// Each loose object is read and checked against its id, written into a
    /// pack, and deleted only once that pack and its index are durable and
    /// have their names — synced, whatever the store's durability. One that
    /// does not verify is left where it is and reported, unless a pack holds
    /// a sound copy of the object, in which case the file is only in that
    /// copy's way and is deleted.
    ///
    /// A loose object that is already in a pack is simply deleted when the
    /// pack is at least as young as the file — a repack that crashed before
    /// its deletions leaves exactly that. When the file is younger, the
    /// object was stored again after it was packed, and deleting the file
    /// would throw away the only record of that; it is packed again, and the
    /// older copy buried.
    ///
    /// Objects may be stored while this runs. One stored again after it was
    /// listed keeps its loose file, because that file's timestamp is what
    /// tells a collection the object is in use.
    ///
    /// Refused with [`ObjectError::UnreadablePack`] while the store has a
    /// pack it cannot read. A pack that is only missing its index is read
    /// all the same, and is given its index back here.
    pub fn repack(&self, options: &RepackOptions) -> Result<RepackReport> {
        let _maintenance = self.maintenance();
        let mut report = RepackReport {
            dry_run: options.dry_run,
            ..Default::default()
        };
        let packs = self.sound_packs_read_afresh()?;
        if !options.dry_run {
            report.indexes_rebuilt = self.write_missing_indexes(&packs)?;
            report.leftovers_removed = self.remove_leftovers(options.leftover_grace)?;
        }

        let youngest = (!options.min_age.is_zero()).then(|| {
            SystemTime::now()
                .checked_sub(options.min_age)
                .unwrap_or(SystemTime::UNIX_EPOCH)
        });
        let mut candidates: Vec<(ObjectId, SystemTime)> = Vec::new();
        self.for_each_loose(|id, entry| {
            // No metadata means it was deleted a moment ago; no timestamp
            // means there is no telling later whether it was stored again.
            let Ok(written) = entry.metadata().and_then(|metadata| metadata.modified()) else {
                return Ok(());
            };
            if youngest.is_some_and(|youngest| written > youngest) {
                report.too_young += 1;
            } else {
                candidates.push((id, written));
            }
            Ok(())
        })?;
        candidates.sort_unstable();
        if candidates.is_empty() {
            return Ok(report);
        }
        let packs = self.current_packs();

        // Split what a pack already answers for from what has to be packed.
        // A loose file is only ever given up for a packed copy that reads
        // back and is no older than the file.
        let mut removable: Vec<(ObjectId, SystemTime)> = Vec::new();
        let mut to_pack: Vec<(ObjectId, SystemTime, bool)> = Vec::new();
        for (id, written) in candidates {
            match packs.written_at(&id) {
                None => to_pack.push((id, written, false)),
                Some(packed) if packed.is_none_or(|packed| packed < written) => {
                    to_pack.push((id, written, true))
                }
                Some(_) => match packs.read(&id) {
                    Ok(Some(_)) => removable.push((id, written)),
                    Ok(None) => to_pack.push((id, written, false)),
                    Err(e) => report
                        .skipped
                        .push((id, RepackSkip::PackedCopyDamaged(e.to_string()))),
                },
            }
        }
        let duplicates = removable.len();
        let mut superseded: Vec<ObjectId> = Vec::new();
        // Loose files that do not read back, in front of a packed copy that
        // does.
        let mut damaged: Vec<(ObjectId, SystemTime)> = Vec::new();

        let temporary_directory = self.root.join("tmp");
        let mut writer: Option<PackWriter> = None;
        let mut pending_bytes = 0u64;
        let mut sealed: Vec<SealedPack> = Vec::new();
        for (id, written, packed_before) in to_pack {
            let StoredObject { kind, bytes, .. } = match self.get_loose(&id) {
                Ok(Some(object)) => object,
                // Removed since it was listed.
                Ok(None) => continue,
                // A write that was cut short, in front of the copy it was
                // refreshing: the pack still answers for the object, and the
                // file is only in its way.
                Err(_) if packed_before && matches!(packs.read(&id), Ok(Some(_))) => {
                    damaged.push((id, written));
                    continue;
                }
                Err(e) => {
                    report
                        .skipped
                        .push((id, RepackSkip::Damaged(e.to_string())));
                    continue;
                }
            };
            report.objects_packed += 1;
            report.bytes_packed += bytes.len() as u64;
            if pending_bytes == 0 {
                report.packs_written += 1;
                pending_bytes = PACK_HEADER_LEN + CHECKSUM_LEN as u64;
            }
            pending_bytes += RECORD_HEADER_LEN + bytes.len() as u64;
            if !options.dry_run {
                let open = match &mut writer {
                    Some(open) => open,
                    none => none.insert(PackWriter::create(&temporary_directory)?),
                };
                open.add(id, kind, &bytes, written)?;
            }
            if packed_before {
                report.objects_repacked += 1;
                superseded.push(id);
            }
            removable.push((id, written));
            if pending_bytes >= options.max_pack_bytes {
                pending_bytes = 0;
                if let Some(full) = writer.take() {
                    sealed.push(full.seal()?);
                }
            }
        }
        if let Some(last) = writer.take() {
            sealed.push(last.seal()?);
        }

        if options.dry_run {
            report.loose_removed = (removable.len() + damaged.len()) as u64;
            report.duplicates_removed = duplicates as u64;
            report.damaged_removed = damaged.len() as u64;
            return Ok(report);
        }

        let published = self.publish_packs(&sealed)?;

        // The copies that were packed again are now dead weight in the packs
        // that had them first. Burying them there is what lets a compaction
        // see that weight. A pack that came out under a name it already had
        // is the new copy, not an old one.
        if !superseded.is_empty() {
            let packs = self.current_packs();
            for pack in &packs.packs {
                if published.contains(&pack.name) {
                    continue;
                }
                for id in &superseded {
                    self.bury(pack, id)?;
                }
            }
            self.sync_removals()?;
        }

        // Only now, with every packed copy durable and visible, do the loose
        // ones go — each one checked against the packs as they now are, so
        // that no mistake above this line can cost an object.
        let packs = self.current_packs();
        for (index, (id, listed)) in removable.iter().enumerate() {
            if !packs.holds(id) {
                return Err(ObjectError::Corrupt(format!(
                    "object {id} was packed and is in no pack; its loose file was kept"
                )));
            }
            match self.remove_loose_if(id, |written| written == Some(*listed))? {
                Taken::Removed => {
                    report.loose_removed += 1;
                    if index < duplicates {
                        report.duplicates_removed += 1;
                    }
                }
                Taken::Gone => {}
                Taken::StoredAgain => report.skipped.push((*id, RepackSkip::StoredAgain)),
            }
        }
        for (id, listed) in &damaged {
            if !packs.holds(id) {
                continue;
            }
            // Written again since it was listed, and whole this time: then
            // it is an object stored again, and the next repack's to move.
            if self.remove_loose_if(id, |written| written == Some(*listed))? == Taken::Removed {
                report.loose_removed += 1;
                report.damaged_removed += 1;
            }
        }
        Ok(report)
    }

    /// Give finished packs their names, make the names durable, and start
    /// reading from them.
    fn publish_packs(&self, sealed: &[SealedPack]) -> Result<Vec<String>> {
        if sealed.is_empty() {
            return Ok(Vec::new());
        }
        // Before the first pack exists, so that no crash can leave packs in
        // a store that still claims to have none.
        self.require_format_v2()?;
        let directory = self.packs_directory();
        if !directory.exists() {
            fs::create_dir_all(&directory).map_err(io_err("create the packs directory"))?;
            sync_directory_strictly(&self.root)?;
        }
        let scanning = self.scan_lock();
        let mut names = Vec::with_capacity(sealed.len());
        for pack in sealed {
            let (pack_path, index_path, tombstone_path) = Pack::paths(&directory, &pack.name);
            let replaced = fs::metadata(&pack_path)
                .and_then(|metadata| metadata.modified())
                .ok();
            place(&pack.pack.0, &pack_path, "publish pack")?;
            // A pack is named for its content, so this name may have been in
            // use before, and tombstones may be left from then. Every object
            // in the pack being published is wanted — it was just read from
            // a loose file or from a pack that had not buried it — so none
            // of them apply any more, and leaving them would bury an object
            // whose only other copy is about to be deleted.
            match fs::remove_file(&tombstone_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_err("clear stale pack tombstones")(e)),
            }
            place(&pack.index.0, &index_path, "publish pack index")?;
            // The pack is as old as the youngest object in it — and no older
            // than a pack of the same name it replaced, which answered for
            // the same objects. Stamped here and not while it was a
            // temporary file, so that a file left by a crash shows the age
            // of the crash. Where the stamp cannot be set the pack is as old
            // as this moment, which errs toward keeping.
            if let Some(youngest) = pack.youngest.max(replaced) {
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .open(&pack_path)
                    .and_then(|file| file.set_modified(youngest));
            }
            names.push(pack.name.clone());
        }
        // The names have to be durable before anything they replace is
        // deleted, and a directory that would not sync has not promised
        // that. The caller stops here, with its sources untouched.
        sync_directory_strictly(&directory)?;
        let packs = self.scan_packs(&scanning, &names)?;
        // Whoever called is about to delete what these packs replace.
        for name in &names {
            if !packs.packs.iter().any(|pack| &pack.name == name) {
                let why = packs
                    .ignored
                    .iter()
                    .find(|ignored| &ignored.name == name)
                    .map_or("it is not in the directory", |ignored| ignored.why.as_str());
                return Err(ObjectError::Corrupt(format!(
                    "pack {name} was written and does not read back: {why}"
                )));
            }
        }
        Ok(names)
    }

    /// Rewrite packs without the objects that were removed from them.
    ///
    /// The replacement is published and made durable first, and only then is
    /// the old pack retired — index, then pack, then tombstones — so that at
    /// every moment each object still wanted is in a pack that is whole.
    ///
    /// Refused with [`ObjectError::UnreadablePack`] while the store has a
    /// pack it cannot read.
    pub fn compact_packs(&self, options: &CompactOptions) -> Result<CompactReport> {
        let _maintenance = self.maintenance();
        let mut report = CompactReport {
            dry_run: options.dry_run,
            ..Default::default()
        };
        let mut packs = self.sound_packs_read_afresh()?;
        if !options.dry_run {
            report.indexes_rebuilt = self.write_missing_indexes(&packs)?;
            report.leftovers_removed = self.remove_leftovers(options.leftover_grace)?;
            packs = self.current_packs();
        }

        let mut chosen: Vec<Arc<Pack>> = Vec::new();
        let mut small: Vec<Arc<Pack>> = Vec::new();
        for pack in &packs.packs {
            let usage = pack.usage();
            let total = usage.live_bytes + usage.dead_bytes;
            let dead_enough = usage.dead_objects > 0
                && usage.dead_bytes as f64 >= options.min_dead_ratio * total as f64;
            if options.force || dead_enough {
                chosen.push(pack.clone());
            } else if pack.file_len < options.small_pack_bytes {
                small.push(pack.clone());
            }
        }
        // Folding one small pack into nothing would only write it out again.
        if chosen.len() + small.len() >= 2 {
            chosen.append(&mut small);
        }
        if chosen.is_empty() {
            return Ok(report);
        }
        chosen.sort_by(|a, b| a.name.cmp(&b.name));

        // What comes out is as young as the youngest pack that went in. Not
        // younger: a pack rewritten to drop what was removed must not make
        // everything else in it look newly stored, or a store compacted
        // often would never be collected.
        let ages: Vec<SystemTime> = chosen
            .iter()
            .map(|pack| pack.written_at().unwrap_or_else(SystemTime::now))
            .collect();

        // Everything still wanted from the chosen packs, in id order, with
        // the copies of one object next to each other.
        let mut live: Vec<(ObjectId, usize, Entry)> = Vec::new();
        for (source, pack) in chosen.iter().enumerate() {
            let tombstones = pack.tombstones.read().unwrap_or_else(|e| e.into_inner());
            for entry in pack.entries() {
                if tombstones.ids.contains(&entry.id) {
                    report.objects_dropped += 1;
                    report.bytes_reclaimed += entry.record_len();
                } else {
                    live.push((entry.id, source, entry));
                }
            }
        }
        live.sort_unstable_by_key(|(id, source, _)| (*id, *source));

        let temporary_directory = self.root.join("tmp");
        let mut writer: Option<PackWriter> = None;
        let mut pending_bytes = 0u64;
        let mut sealed: Vec<SealedPack> = Vec::new();
        // Chosen packs that hold something nothing else could supply.
        let mut irreplaceable: BTreeSet<usize> = BTreeSet::new();
        for copies in live.chunk_by(|a, b| a.0 == b.0) {
            let id = copies[0].0;
            report.bytes_reclaimed += copies[1..]
                .iter()
                .map(|(_, _, entry)| entry.record_len())
                .sum::<u64>();
            if options.dry_run {
                report.objects_kept += 1;
                if pending_bytes == 0 {
                    report.packs_written += 1;
                    pending_bytes = PACK_HEADER_LEN + CHECKSUM_LEN as u64;
                }
                pending_bytes += copies[0].2.record_len();
                if pending_bytes >= options.max_pack_bytes {
                    pending_bytes = 0;
                }
                continue;
            }
            let stored = copies
                .iter()
                .map(|(_, source, _)| ages[*source])
                .max()
                .unwrap_or_else(SystemTime::now);
            let mut sound = None;
            let mut failure = None;
            for (_, source, entry) in copies {
                match chosen[*source].read(entry) {
                    Ok(object) => {
                        sound = Some(object);
                        break;
                    }
                    Err(e) => failure = failure.or(Some(e)),
                }
            }
            let Some(object) = sound else {
                // Unreadable is not the same as unwanted. Every pack that
                // holds a copy stays as it is, damage and all, for whoever
                // comes to repair it.
                irreplaceable.extend(copies.iter().map(|(_, source, _)| *source));
                let why = failure.map(|e| e.to_string()).unwrap_or_default();
                report.damaged.push((id, why));
                continue;
            };
            report.objects_kept += 1;
            if pending_bytes == 0 {
                report.packs_written += 1;
                pending_bytes = PACK_HEADER_LEN + CHECKSUM_LEN as u64;
            }
            pending_bytes += RECORD_HEADER_LEN + object.bytes.len() as u64;
            let open = match &mut writer {
                Some(open) => open,
                none => none.insert(PackWriter::create(&temporary_directory)?),
            };
            open.add(id, object.kind, &object.bytes, stored)?;
            if pending_bytes >= options.max_pack_bytes {
                pending_bytes = 0;
                if let Some(full) = writer.take() {
                    sealed.push(full.seal()?);
                }
            }
        }
        if options.dry_run {
            report.packs_rewritten = chosen.len() as u64;
            return Ok(report);
        }
        if let Some(last) = writer.take() {
            sealed.push(last.seal()?);
        }

        let published = self.publish_packs(&sealed)?;

        // A pack whose content did not change comes out under the name it
        // went in with, and is the replacement, not something to retire.
        let retiring: Vec<usize> = (0..chosen.len())
            .filter(|source| {
                !irreplaceable.contains(source) && !published.contains(&chosen[*source].name)
            })
            .collect();
        // Before anything is deleted, every object the retiring packs still
        // answer for has to be found in a pack that is staying — so that no
        // mistake above this line can cost an object.
        let staying = self.current_packs();
        for (id, source, _) in &live {
            let covered = !retiring.contains(source)
                || staying.packs.iter().any(|pack| {
                    !retiring
                        .iter()
                        .any(|source| chosen[*source].name == pack.name)
                        && pack.find_live(id).is_some()
                });
            if !covered {
                return Err(ObjectError::Corrupt(format!(
                    "object {id} would not survive the compaction; nothing was retired"
                )));
            }
        }
        let scanning = self.scan_lock();
        for source in retiring {
            let pack = &chosen[source];
            // Index first. Stopped after it, the pack is still a pack: it is
            // read without its index and retired by the next compaction. The
            // other way round would leave an index whose pack is gone, which
            // is how a lost pack looks.
            for path in [&pack.index_path, &pack.pack_path, &pack.tombstone_path] {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_err("retire pack")(e)),
                }
            }
            report.packs_rewritten += 1;
        }
        let synced = sync_directory_strictly(&self.packs_directory());
        self.scan_packs(&scanning, &[])?;
        synced?;
        Ok(report)
    }

    /// Delete what a crashed repack, compaction or writer left behind:
    /// temporary files, and tombstones whose pack is gone. Only files older
    /// than `grace` are touched, because a young one may belong to something
    /// still running.
    ///
    /// Nothing under a pack's own name is deleted here but those tombstones.
    /// A pack file without an index is not a leftover to this code, whatever
    /// made it: it is read like any other pack, and gets its index back. An
    /// index without a pack file is a pack that has been lost, and that is
    /// reported until someone who knows what happened removes it.
    fn remove_leftovers(&self, grace: Duration) -> Result<u64> {
        let cutoff = SystemTime::now()
            .checked_sub(grace)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let stale = |entry: &fs::DirEntry| {
            entry.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.modified().is_ok_and(|written| written <= cutoff)
            })
        };
        let mut removed = 0u64;

        if let Ok(listing) = fs::read_dir(self.root.join("tmp")) {
            for entry in listing {
                let entry = entry.map_err(io_err("scan the temporary directory"))?;
                if stale(&entry) && fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }

        Ok(removed + self.remove_orphan_tombstones(Some(cutoff))?)
    }

    /// Delete tombstone files whose pack is gone, index and all: the last
    /// step of retiring a pack, left undone. With a cutoff, only those at
    /// least that old.
    fn remove_orphan_tombstones(&self, cutoff: Option<SystemTime>) -> Result<u64> {
        let Ok(listing) = fs::read_dir(self.packs_directory()) else {
            return Ok(0);
        };
        let mut packs = BTreeSet::new();
        let mut tombstones = Vec::new();
        for entry in listing {
            let entry = entry.map_err(io_err("scan the packs directory"))?;
            let file_name = entry.file_name().to_string_lossy().to_string();
            if let Some(name) =
                pack_name(&file_name, ".pack").or_else(|| pack_name(&file_name, ".idx"))
            {
                packs.insert(name.to_string());
            } else if let Some(name) = pack_name(&file_name, ".del") {
                tombstones.push((name.to_string(), entry));
            }
        }
        let mut removed = 0u64;
        for (name, entry) in tombstones {
            let old_enough = cutoff.is_none_or(|cutoff| {
                entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|written| written <= cutoff)
            });
            if !packs.contains(&name) && old_enough && fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        if removed > 0 && self.syncs() {
            sync_directory(&self.packs_directory());
        }
        Ok(removed)
    }

    /// Turn every pack back into loose objects.
    ///
    /// This is the way back for a store that has to be opened by a build
    /// from before packs existed. Such a build reads only loose objects: it
    /// would find every packed one missing, and a collection run by it would
    /// delete whatever those were keeping alive. After an unpack that leaves
    /// no pack behind, the store is at format 1 again and holds nothing an
    /// older build cannot see.
    ///
    /// Each object still wanted is written as a loose file — with its pack's
    /// age, so a store unpacked is not a store made young — and the files and
    /// their directories are forced down before any pack is deleted, whatever
    /// the store's durability. Objects removed from a pack stay removed. A
    /// pack holding an object that does not read back is left where it is and
    /// reported, and the store stays at format 2 for as long as it is there.
    pub fn unpack(&self, options: &UnpackOptions) -> Result<UnpackReport> {
        let _maintenance = self.maintenance();
        let mut report = UnpackReport {
            dry_run: options.dry_run,
            format: self.format(),
            ..Default::default()
        };
        let packs = self.sound_packs_read_afresh()?;

        let mut written: Vec<PathBuf> = Vec::new();
        let mut done: BTreeSet<ObjectId> = BTreeSet::new();
        // Packs that hold something no loose file could be made for.
        let mut irreplaceable: BTreeSet<usize> = BTreeSet::new();
        for (source, pack) in packs.packs.iter().enumerate() {
            for entry in pack.entries() {
                if pack.is_buried(&entry.id) {
                    continue;
                }
                if !done.insert(entry.id) {
                    continue;
                }
                if matches!(self.get_loose(&entry.id), Ok(Some(_))) {
                    report.objects_already_loose += 1;
                    // Sound, but perhaps not flushed yet, and about to be
                    // the only copy.
                    if !options.dry_run {
                        written.push(self.loose_path(&entry.id));
                    }
                    continue;
                }
                let object = match packs.read(&entry.id) {
                    Ok(Some(object)) => object,
                    Ok(None) => continue,
                    Err(e) => {
                        for (holder, other) in packs.packs.iter().enumerate() {
                            if other.find_live(&entry.id).is_some() {
                                irreplaceable.insert(holder);
                            }
                        }
                        irreplaceable.insert(source);
                        report.damaged.push((entry.id, e.to_string()));
                        continue;
                    }
                };
                if options.dry_run {
                    report.objects_unpacked += 1;
                    report.bytes_unpacked += object.bytes.len() as u64;
                    continue;
                }
                let stored = packs.written_at(&entry.id).flatten();
                let (path, wrote) =
                    self.restore_loose(&entry.id, object.kind, &object.bytes, stored)?;
                if wrote {
                    report.objects_unpacked += 1;
                    report.bytes_unpacked += object.bytes.len() as u64;
                } else {
                    // Stored again since it was looked for a moment ago.
                    report.objects_already_loose += 1;
                }
                written.push(path);
            }
        }
        report.packs_removed = (packs.packs.len() - irreplaceable.len()) as u64;
        if options.dry_run {
            return Ok(report);
        }

        // Every loose file that now stands in for a packed object, then
        // every directory one is in, before the first pack goes.
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        for path in &written {
            let file = fs::OpenOptions::new()
                .read(true)
                .write(cfg!(windows))
                .open(path)
                .map_err(io_err("open object for sync"))?;
            sync_file(&file, "sync object")?;
            if let Some(parent) = path.parent() {
                directories.insert(parent.to_path_buf());
            }
        }
        for directory in &directories {
            sync_directory_strictly(directory)?;
        }
        if !directories.is_empty() {
            sync_directory_strictly(&self.root.join("loose"))?;
        }

        let directory = self.packs_directory();
        let emptied = {
            let scanning = self.scan_lock();
            for (source, pack) in packs.packs.iter().enumerate() {
                if irreplaceable.contains(&source) {
                    continue;
                }
                for path in [&pack.index_path, &pack.pack_path, &pack.tombstone_path] {
                    match fs::remove_file(path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(io_err("retire pack")(e)),
                    }
                }
            }
            self.remove_orphan_tombstones(None)?;
            if directory.exists() {
                sync_directory_strictly(&directory)?;
            }
            self.scan_packs(&scanning, &[])?;
            pack_listing(&directory)?.is_empty()
        };
        // Only a store with no pack file of any kind left is a format 1
        // store again. The version goes down after the last pack is gone,
        // the mirror of going up before the first one arrives.
        if emptied && self.format() != STORE_FORMAT_V1 {
            self.write_format(STORE_FORMAT_V1)?;
        }
        if emptied {
            let _ = fs::remove_dir(&directory);
        }
        report.format = self.format();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ObjectStore;

    fn store() -> (tempfile::TempDir, FsObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path().join("objects"))
            .unwrap()
            .with_durability(Durability::Never);
        (dir, store)
    }

    fn pack_files(store: &FsObjectStore, extension: &str) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = fs::read_dir(store.packs_directory())
            .map(|listing| {
                listing
                    .map(|entry| entry.unwrap().path())
                    .filter(|path| path.extension().is_some_and(|e| e == extension))
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// Write `objects` as one sealed pack and give it its name in `dir`.
    fn write_pack(dir: &Path, objects: &[(ObjectKind, &[u8])]) -> String {
        let mut ordered: Vec<(ObjectId, ObjectKind, &[u8])> = objects
            .iter()
            .map(|(kind, bytes)| (ObjectId::compute(*kind, bytes), *kind, *bytes))
            .collect();
        ordered.sort();
        let mut writer = PackWriter::create(dir).unwrap();
        for (id, kind, bytes) in ordered {
            writer.add(id, kind, bytes, SystemTime::now()).unwrap();
        }
        let sealed = writer.seal().unwrap();
        let (pack, index, _) = Pack::paths(dir, &sealed.name);
        place(&sealed.pack.0, &pack, "publish pack").unwrap();
        place(&sealed.index.0, &index, "publish pack index").unwrap();
        sealed.name
    }

    fn why(result: std::result::Result<Pack, Unusable>) -> String {
        match result {
            Ok(_) => panic!("the pack opened"),
            Err(Unusable::Gone) => "gone".to_string(),
            Err(Unusable::Because(why)) | Err(Unusable::Damaged(why)) => why,
        }
    }

    #[test]
    fn a_store_shared_between_threads_stays_shareable() {
        fn shareable<T: Send + Sync>() {}
        shareable::<FsObjectStore>();
    }

    #[test]
    fn a_written_pack_reads_back_object_by_object() {
        let dir = tempfile::tempdir().unwrap();
        let objects: Vec<(ObjectKind, Vec<u8>)> = (0..50u8)
            .map(|i| {
                let kind = if i % 3 == 0 {
                    ObjectKind::Chunk
                } else {
                    ObjectKind::Application(u32::from(i))
                };
                (kind, vec![i; usize::from(i) * 7])
            })
            .collect();
        let borrowed: Vec<(ObjectKind, &[u8])> =
            objects.iter().map(|(k, b)| (*k, b.as_slice())).collect();
        let name = write_pack(dir.path(), &borrowed);

        let pack = Pack::open(dir.path(), &name).ok().unwrap();
        assert_eq!(pack.count, 50);
        let ids: Vec<ObjectId> = pack.entries().map(|entry| entry.id).collect();
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
        for (kind, bytes) in &objects {
            let id = ObjectId::compute(*kind, bytes);
            let object = pack.read(&pack.find_live(&id).unwrap()).unwrap();
            assert_eq!((object.kind, &object.bytes), (*kind, bytes));
        }
        assert!(pack.find(&ObjectId::from_blake3([9; 32])).is_none());
    }

    #[test]
    fn the_same_objects_make_the_same_pack() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let objects: [(ObjectKind, &[u8]); 3] = [
            (ObjectKind::Tree, b"one"),
            (ObjectKind::Commit, b"two"),
            (ObjectKind::Chunk, b"three"),
        ];
        let mut reversed = objects;
        reversed.reverse();
        let first = write_pack(a.path(), &objects);
        let second = write_pack(b.path(), &reversed);
        assert_eq!(first, second);
        let read = |dir: &Path, extension: &str| {
            fs::read(dir.join(format!("pack-{first}.{extension}"))).unwrap()
        };
        assert_eq!(read(a.path(), "pack"), read(b.path(), "pack"));
        assert_eq!(read(a.path(), "idx"), read(b.path(), "idx"));

        // And the name is what the module says it is.
        let content = read(a.path(), "pack");
        assert_eq!(first, cavs_hash::to_hex(&checksum_of(&content))[..32]);
        let body = content.len() - CHECKSUM_LEN;
        assert_eq!(checksum_of(&content[..body])[..], content[body..]);
    }

    /// The pack opened, and not from the index file: what was wrong with it?
    fn rebuilt(dir: &Path, name: &str, index: &[u8]) -> String {
        let pack = Pack::open(dir, name)
            .ok()
            .expect("a sound pack opens, whatever its index");
        assert_eq!(pack.index, index, "not the index that was written");
        for entry in pack.entries() {
            pack.read(&entry).unwrap();
        }
        pack.index_problem
            .clone()
            .expect("the index file was believed")
    }

    #[test]
    fn an_index_is_believed_only_when_everything_agrees() {
        let dir = tempfile::tempdir().unwrap();
        let name = write_pack(
            dir.path(),
            &[(ObjectKind::Tree, b"a"), (ObjectKind::Tree, b"b")],
        );
        let (pack_path, index_path, _) = Pack::paths(dir.path(), &name);
        let index = fs::read(&index_path).unwrap();
        let pack = fs::read(&pack_path).unwrap();
        let opened = Pack::open(dir.path(), &name).ok().unwrap();
        assert!(opened.index_problem.is_none());
        drop(opened);

        // Any one byte, anywhere: the index is set aside, and the pack is
        // read from one worked out again that is the same to the byte.
        for at in [0, 9, 12, INDEX_HEADER_LEN + 3, index.len() - 1] {
            let mut bad = index.clone();
            bad[at] ^= 0x01;
            fs::write(&index_path, &bad).unwrap();
            rebuilt(dir.path(), &name, &index);
        }
        fs::write(&index_path, &index[..index.len() - 7]).unwrap();
        assert!(rebuilt(dir.path(), &name, &index).contains("checksum"));
        fs::write(&index_path, b"short").unwrap();
        assert!(rebuilt(dir.path(), &name, &index).contains("cut short"));
        fs::remove_file(&index_path).unwrap();
        assert!(rebuilt(dir.path(), &name, &index).contains("missing"));

        // A sound index beside a pack it was not built for. Neither can
        // vouch for the other now, and the pack cannot vouch for itself.
        fs::write(&index_path, &index).unwrap();
        let mut other = pack.clone();
        let last = other.len() - 1;
        other[last] ^= 0x01;
        fs::write(&pack_path, &other).unwrap();
        let both = why(Pack::open(dir.path(), &name));
        assert!(both.contains("not built for"), "{both}");
        assert!(both.contains("fails its checksum"), "{both}");
        // And a pack damaged in the middle, with no index to open it by.
        let mut other = pack.clone();
        other[PACK_HEADER_LEN as usize + RECORD_HEADER_LEN as usize] ^= 0x01;
        fs::write(&pack_path, &other).unwrap();
        fs::remove_file(&index_path).unwrap();
        assert!(why(Pack::open(dir.path(), &name)).contains("fails its checksum"));
        fs::write(&pack_path, &pack[..pack.len() - 7]).unwrap();
        assert!(matches!(
            Pack::open(dir.path(), &name),
            Err(Unusable::Damaged(_))
        ));

        fs::write(&index_path, &index).unwrap();
        fs::remove_file(&pack_path).unwrap();
        assert!(why(Pack::open(dir.path(), &name)).contains("missing"));
        fs::remove_file(&index_path).unwrap();
        assert_eq!(why(Pack::open(dir.path(), &name)), "gone");

        fs::write(&pack_path, &pack).unwrap();
        fs::write(&index_path, &index).unwrap();
        assert!(Pack::open(dir.path(), &name)
            .ok()
            .unwrap()
            .index_problem
            .is_none());
    }

    /// An index that checks out and still lies has to be caught too: the
    /// checksum only proves it is the file that was written.
    #[test]
    fn an_index_that_points_outside_its_pack_is_not_believed() {
        let dir = tempfile::tempdir().unwrap();
        let name = write_pack(
            dir.path(),
            &[(ObjectKind::Tree, b"a"), (ObjectKind::Tree, b"b")],
        );
        let (_, index_path, _) = Pack::paths(dir.path(), &name);
        let index = fs::read(&index_path).unwrap();
        let reseal = |mut body: Vec<u8>| {
            body.truncate(index.len() - CHECKSUM_LEN);
            let trailer = checksum_of(&body);
            body.extend_from_slice(&trailer);
            fs::write(&index_path, &body).unwrap();
        };

        let mut far = index.clone();
        let len_at = INDEX_HEADER_LEN + ID_LEN + 12;
        far[len_at..len_at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        reseal(far);
        assert!(rebuilt(dir.path(), &name, &index).contains("outside"));

        let mut swapped = index.clone();
        let (first, second) = (INDEX_HEADER_LEN, INDEX_HEADER_LEN + INDEX_ENTRY_LEN);
        swapped[first..first + INDEX_ENTRY_LEN]
            .copy_from_slice(&index[second..][..INDEX_ENTRY_LEN]);
        swapped[second..second + INDEX_ENTRY_LEN]
            .copy_from_slice(&index[first..][..INDEX_ENTRY_LEN]);
        reseal(swapped);
        assert!(rebuilt(dir.path(), &name, &index).contains("id order"));
    }

    /// An index worked out from a pack is the index that was written with
    /// it, for packs of every shape.
    #[test]
    fn an_index_worked_out_from_its_pack_is_the_one_that_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let bodies: Vec<Vec<u8>> = (0..200u32)
            .map(|i| [&i.to_le_bytes()[..], &vec![7u8; i as usize % 9]].concat())
            .collect();
        for count in [0usize, 1, 2, 200] {
            let objects: Vec<(ObjectKind, &[u8])> = bodies[..count]
                .iter()
                .enumerate()
                .map(|(i, body)| {
                    let kind = match i % 3 {
                        0 => ObjectKind::Chunk,
                        1 => ObjectKind::Tree,
                        _ => ObjectKind::Application(i as u32),
                    };
                    (kind, body.as_slice())
                })
                .collect();
            let name = write_pack(dir.path(), &objects);
            let (_, index_path, _) = Pack::paths(dir.path(), &name);
            let index = fs::read(&index_path).unwrap();
            fs::remove_file(&index_path).unwrap();
            rebuilt(dir.path(), &name, &index);
        }
    }

    /// A collection and a repack decide about a loose file where it lies.
    /// Moved anywhere else while it is judged, an object that is then kept
    /// would be missing for as long as the judging took — and for good, if
    /// the process died before it was put back.
    #[test]
    fn a_loose_file_is_judged_where_it_lies() {
        let (_dir, store) = store();
        let id = store.put_object(ObjectKind::Tree, b"judged").unwrap();
        let path = store.loose_path(&id);
        let seen = std::cell::Cell::new(None);
        let taken = store
            .remove_loose_if(&id, |_| {
                seen.set(Some((
                    path.exists(),
                    store.has_object(&id).unwrap(),
                    store.get_object(&id).is_ok(),
                )));
                false
            })
            .unwrap();
        assert_eq!(taken, Taken::StoredAgain);
        assert_eq!(seen.get(), Some((true, true, true)));
        assert!(fs::read_dir(store.root().join("tmp"))
            .unwrap()
            .next()
            .is_none());
        assert_eq!(store.get_object(&id).unwrap().bytes, b"judged");

        assert_eq!(
            store.remove_loose_if(&id, |_| true).unwrap(),
            Taken::Removed
        );
        assert_eq!(store.remove_loose_if(&id, |_| true).unwrap(), Taken::Gone);
    }

    /// A loose file that does not read is replaced when its object is stored
    /// again. The new file takes the name under the lock the old one is
    /// judged under: arriving between a remover's look at the old file and
    /// its delete, it would be the file deleted, and the write that made it
    /// would have reported an object stored that is not there.
    #[test]
    fn a_file_stored_while_another_is_judged_is_not_the_one_deleted() {
        let (_dir, store) = store();
        let body: &[u8] = b"stored while judged";
        let id = store.put_object(ObjectKind::Tree, body).unwrap();
        fs::write(store.loose_path(&id), b"").unwrap();
        std::thread::scope(|scope| {
            let writer = std::cell::RefCell::new(None);
            let taken = store
                .remove_loose_if(&id, |_| {
                    writer.replace(Some(
                        scope.spawn(|| store.write_loose(&id, ObjectKind::Tree, body, false)),
                    ));
                    // Long enough for the write to land, were nothing
                    // holding it back.
                    std::thread::sleep(Duration::from_millis(300));
                    true
                })
                .unwrap();
            assert_eq!(taken, Taken::Removed);
            let written = writer.take().unwrap().join().unwrap();
            written.unwrap();
        });
        assert_eq!(store.get_object(&id).unwrap().bytes, body);
    }

    /// An object leaving a pack is given a loose file with the pack's age.
    /// One that already has a loose file was stored again since it was
    /// packed, and keeps that file and its date.
    #[test]
    fn an_object_stored_again_keeps_its_date_when_it_leaves_a_pack() {
        let (_dir, store) = store();
        let long_ago = SystemTime::now() - Duration::from_secs(86_400);
        let body: &[u8] = b"leaving a pack";
        let id = ObjectId::compute(ObjectKind::Tree, body);

        let (path, wrote) = store
            .restore_loose(&id, ObjectKind::Tree, body, Some(long_ago))
            .unwrap();
        assert!(wrote);
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(written <= long_ago + Duration::from_secs(2));

        // Stored again: the date comes forward, and a second restore leaves
        // the file alone.
        store.put_object(ObjectKind::Tree, body).unwrap();
        let fresh = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(fresh > long_ago + Duration::from_secs(3_600));
        let (_, wrote) = store
            .restore_loose(&id, ObjectKind::Tree, body, Some(long_ago))
            .unwrap();
        assert!(!wrote);
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), fresh);

        // A file that does not read is no statement about the object, and
        // is replaced.
        fs::write(&path, b"").unwrap();
        let (_, wrote) = store
            .restore_loose(&id, ObjectKind::Tree, body, Some(long_ago))
            .unwrap();
        assert!(wrote);
        assert_eq!(store.get_object(&id).unwrap().bytes, body);
        assert!(fs::read_dir(store.root().join("tmp"))
            .unwrap()
            .next()
            .is_none());
    }

    /// A store that never syncs its objects has said it can afford to lose
    /// what it is writing. It has not said so of what a repack deletes.
    #[test]
    fn a_repack_syncs_what_it_writes_whatever_the_stores_durability() {
        use crate::store::sync_probe;
        let (_dir, store) = store();
        assert_eq!(store.durability(), Durability::Never);
        for i in 0..20u8 {
            store.put_object(ObjectKind::Tree, &[i]).unwrap();
        }
        assert_eq!(sync_probe::syncs(), 0, "an object was synced");

        store.repack(&RepackOptions::default()).unwrap();
        // The store's new format, the pack and its index.
        assert_eq!(sync_probe::syncs(), 3);

        let before = sync_probe::syncs();
        for id in store.list_objects().unwrap().into_iter().take(10) {
            store.remove_object(&id).unwrap();
        }
        assert_eq!(sync_probe::syncs(), before, "a removal was synced");
        store.compact_packs(&CompactOptions::default()).unwrap();
        assert_eq!(sync_probe::syncs(), before + 2);

        let before = sync_probe::syncs();
        store.unpack(&UnpackOptions::default()).unwrap();
        // Ten loose objects and the store's format.
        assert_eq!(sync_probe::syncs(), before + 11);
    }

    /// The names of a new pack have to be durable before what it replaces is
    /// deleted. A directory that will not sync has not made them so.
    #[test]
    fn nothing_is_deleted_when_the_packs_directory_will_not_sync() {
        use crate::store::sync_probe;
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                sync_probe::fail_directory_syncs(false);
            }
        }
        let (_dir, store) = store();
        let ids: Vec<ObjectId> = (0..20u8)
            .map(|i| store.put_object(ObjectKind::Tree, &[i]).unwrap())
            .collect();
        let loose = |store: &FsObjectStore| {
            let mut count = 0;
            store
                .for_each_loose(|_, _| {
                    count += 1;
                    Ok(())
                })
                .unwrap();
            count
        };

        let _restore = Restore;
        sync_probe::fail_directory_syncs(true);
        assert!(store.repack(&RepackOptions::default()).is_err());
        assert_eq!(loose(&store), 20, "loose objects went without their pack");
        sync_probe::fail_directory_syncs(false);
        let report = store.repack(&RepackOptions::default()).unwrap();
        assert_eq!(report.loose_removed, 20);
        assert_eq!(loose(&store), 0);

        for id in &ids[..10] {
            store.remove_object(id).unwrap();
        }
        let packs = pack_files(&store, "pack");
        sync_probe::fail_directory_syncs(true);
        assert!(store.compact_packs(&CompactOptions::default()).is_err());
        for pack in &packs {
            assert!(pack.exists(), "a pack was retired for an unsynced one");
        }
        assert!(store.unpack(&UnpackOptions::default()).is_err());
        for pack in &packs {
            assert!(pack.exists(), "a pack went for unsynced loose objects");
        }
        sync_probe::fail_directory_syncs(false);

        let reopened = FsObjectStore::open(store.root()).unwrap();
        for store in [&store, &reopened] {
            for id in &ids[10..] {
                assert!(store.get_object(id).is_ok());
            }
            assert_eq!(store.list_objects().unwrap().len(), 10);
        }
    }

    #[test]
    fn a_tombstone_file_survives_a_torn_tail_and_a_bad_record() {
        let pack = [7u8; CHECKSUM_LEN];
        let ids: Vec<ObjectId> = (0..4u8).map(|i| ObjectId::from_blake3([i; 32])).collect();
        let mut raw = Vec::new();
        for id in &ids {
            raw.extend_from_slice(&tombstone_record(&pack, id));
        }
        assert_eq!(parse_tombstones(&pack, &raw).len(), 4);

        // Cut anywhere inside the last record: the first three still count.
        for cut in 1..TOMBSTONE_LEN {
            let torn = &raw[..raw.len() - cut];
            let read = parse_tombstones(&pack, torn);
            assert_eq!(read.len(), 3, "cut {cut}");
            assert!(!read.contains(&ids[3]));
        }
        // A record that does not check costs only itself.
        let mut bad = raw.clone();
        bad[TOMBSTONE_LEN + 5] ^= 0xff;
        let read = parse_tombstones(&pack, &bad);
        assert_eq!(read.len(), 3);
        assert!(!read.contains(&ids[1]));
        // And tombstones written for another pack bury nothing here.
        assert!(parse_tombstones(&[8u8; CHECKSUM_LEN], &raw).is_empty());
    }

    #[test]
    fn appending_after_a_torn_tombstone_keeps_the_records_aligned() {
        let (_dir, store) = store();
        let ids: Vec<ObjectId> = (0..6u8)
            .map(|i| store.put_object(ObjectKind::Tree, &[i]).unwrap())
            .collect();
        store.repack(&RepackOptions::default()).unwrap();
        assert!(store.remove_object(&ids[0]).unwrap());
        assert!(store.remove_object(&ids[1]).unwrap());

        let tombstones = pack_files(&store, "del").pop().unwrap();
        let raw = fs::read(&tombstones).unwrap();
        fs::write(&tombstones, &raw[..raw.len() - 10]).unwrap();
        // This handle still remembers both; the file only remembers one.
        assert!(store.remove_object(&ids[2]).unwrap());
        assert_eq!(
            fs::read(&tombstones).unwrap().len(),
            2 * TOMBSTONE_LEN,
            "the torn record was not cut off before the next one was added"
        );

        let reopened = FsObjectStore::open(store.root()).unwrap();
        assert!(!reopened.has_object(&ids[0]).unwrap());
        assert!(
            reopened.has_object(&ids[1]).unwrap(),
            "its tombstone was torn"
        );
        assert!(!reopened.has_object(&ids[2]).unwrap());
        assert_eq!(reopened.get_object(&ids[1]).unwrap().bytes, vec![1u8]);
    }

    /// The case that makes content-named packs and tombstones dangerous
    /// together: a pack is emptied, and then the same objects are packed
    /// again, under the name the old tombstones are filed beside.
    #[test]
    fn packing_the_same_objects_again_does_not_inherit_their_tombstones() {
        let (_dir, store) = store();
        let put = |store: &FsObjectStore| -> Vec<ObjectId> {
            (0..8u8)
                .map(|i| store.put_object(ObjectKind::Tree, &[i, i]).unwrap())
                .collect()
        };
        let ids = put(&store);
        store.repack(&RepackOptions::default()).unwrap();
        let packs = pack_files(&store, "pack");
        for id in &ids {
            assert!(store.remove_object(id).unwrap());
        }
        assert_eq!(store.object_count().unwrap(), 0);
        assert_eq!(pack_files(&store, "del").len(), 1);

        assert_eq!(put(&store), ids);
        let report = store.repack(&RepackOptions::default()).unwrap();
        assert_eq!(report.objects_packed, 8);
        assert_eq!(report.loose_removed, 8);
        assert_eq!(pack_files(&store, "pack"), packs, "not the same pack");
        assert!(pack_files(&store, "del").is_empty());

        for store in [&store, &FsObjectStore::open(store.root()).unwrap()] {
            assert_eq!(store.list_objects().unwrap().len(), 8);
            for id in &ids {
                assert!(store.get_object(id).is_ok(), "{id} was buried");
            }
        }
    }

    /// The same hazard reached through compaction: what is left of one pack
    /// is exactly what another pack, since emptied, used to hold.
    #[test]
    fn compacting_down_to_an_emptied_packs_content_keeps_the_objects() {
        let (_dir, store) = store();
        let x = store.put_object(ObjectKind::Tree, b"x").unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        assert!(store.remove_object(&x).unwrap());

        assert_eq!(store.put_object(ObjectKind::Tree, b"x").unwrap(), x);
        let y = store.put_object(ObjectKind::Tree, b"y").unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        assert_eq!(pack_files(&store, "pack").len(), 2);
        assert!(store.remove_object(&y).unwrap());

        let report = store.compact_packs(&CompactOptions::default()).unwrap();
        assert_eq!(report.objects_dropped, 2);
        assert_eq!(pack_files(&store, "pack").len(), 1);
        assert!(pack_files(&store, "del").is_empty());
        for store in [&store, &FsObjectStore::open(store.root()).unwrap()] {
            assert_eq!(store.get_object(&x).unwrap().bytes, b"x");
            assert!(!store.has_object(&y).unwrap());
            assert_eq!(store.list_objects().unwrap(), vec![x]);
        }
    }

    /// A pack with nothing to drop is rewritten into itself. It must come
    /// out of that still there.
    #[test]
    fn forcing_a_compaction_of_a_clean_pack_leaves_it_in_place() {
        let (_dir, store) = store();
        let ids: Vec<ObjectId> = (0..8u8)
            .map(|i| store.put_object(ObjectKind::Tree, &[i]).unwrap())
            .collect();
        store.repack(&RepackOptions::default()).unwrap();
        let before = pack_files(&store, "pack");

        for _ in 0..2 {
            let report = store.compact_packs(&CompactOptions::forced()).unwrap();
            assert_eq!(report.objects_kept, 8);
            assert_eq!(report.packs_rewritten, 0);
            assert_eq!(pack_files(&store, "pack"), before);
            assert_eq!(pack_files(&store, "idx").len(), 1);
            for id in &ids {
                assert!(store.get_object(id).is_ok());
            }
        }
    }

    /// A view read within moments of the directory changing cannot use the
    /// directory's timestamp to rule out a second change, so it must not try.
    #[test]
    fn a_view_taken_right_after_a_change_is_not_trusted_to_be_current() {
        let view = |changed: Option<SystemTime>, later: Duration| PackSet {
            directory_mtime: changed,
            scanned_at: changed.unwrap_or(SystemTime::UNIX_EPOCH) + later,
            ..PackSet::unloaded()
        };
        let second = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        // A filesystem that keeps fractions of a second settles quickly.
        let fine = second + Duration::from_nanos(123_456_789);
        assert!(view(Some(fine), Duration::ZERO).unsettled());
        assert!(view(Some(fine), Duration::from_millis(50)).unsettled());
        assert!(!view(Some(fine), UNSETTLED_FINE).unsettled());
        // One that stamps whole seconds may be two seconds behind.
        assert!(view(Some(second), Duration::from_millis(2500)).unsettled());
        assert!(!view(Some(second), UNSETTLED_COARSE).unsettled());
        // A clock that ran backwards is no reason to trust it more.
        let earlier = PackSet {
            directory_mtime: Some(fine),
            scanned_at: fine - Duration::from_secs(60),
            ..PackSet::unloaded()
        };
        assert!(earlier.unsettled());
        // No directory, nothing to be unsure about.
        assert!(!view(None, Duration::ZERO).unsettled());
    }

    #[test]
    fn only_old_leftovers_are_cleaned_and_never_a_pack() {
        let (_dir, store) = store();
        let id = store.put_object(ObjectKind::Tree, b"kept").unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        let name = "0".repeat(32);
        let stray = [
            store.root().join("tmp").join("pack-1.2.pack"),
            store.packs_directory().join(format!("pack-{name}.del")),
        ];
        for path in &stray {
            fs::write(path, b"left behind").unwrap();
        }
        let unrelated = store.packs_directory().join("notes.txt");
        fs::write(&unrelated, b"not ours").unwrap();

        // Young: something may still be writing them.
        assert_eq!(
            store.remove_leftovers(Duration::from_secs(3600)).unwrap(),
            0
        );
        assert!(stray.iter().all(|path| path.exists()));

        assert_eq!(store.remove_leftovers(Duration::ZERO).unwrap(), 2);
        assert!(stray.iter().all(|path| !path.exists()));
        assert!(unrelated.exists());

        // Tombstones are leftovers only once their pack is gone, and a pack
        // file is never one — with an index or without, however old.
        store.remove_object(&id).unwrap();
        let own: Vec<PathBuf> = ["pack", "idx", "del"]
            .iter()
            .flat_map(|extension| pack_files(&store, extension))
            .collect();
        assert_eq!(own.len(), 3);
        fs::remove_file(pack_files(&store, "idx").pop().unwrap()).unwrap();
        assert_eq!(store.remove_leftovers(Duration::ZERO).unwrap(), 0);
        assert_eq!(pack_files(&store, "pack").len(), 1);
        assert_eq!(pack_files(&store, "del").len(), 1);
    }
}
