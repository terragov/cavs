//! Where objects live on disk.
//!
//! An object store is a directory. Each object is one file named by its id,
//! carrying a short header that records its class, so the store describes
//! itself: presence is a `stat`, identity is recomputable from the bytes, and
//! there is no separate index that could disagree with what is actually there.
//!
//! Writes are atomic and idempotent. An object is written to a temporary file,
//! fsynced and renamed into place; storing the same object twice leaves one
//! file, and the second time only checks that the first is whole and brings
//! its timestamp forward. A reader never sees a half-written object, and a
//! crash mid-write leaves a stray temporary rather than a corrupt one.
//!
//! One file per object is the right shape for writing and the wrong one for
//! keeping millions of them, so a store can also hold packs — many objects in
//! one file, see [`crate::pack`]. Nothing is ever written into a pack
//! directly: an object arrives loose, and a repack moves it later. Every read
//! looks at the loose file first and at the packs second.

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, SystemTime};

use crate::envelope::{DecodeLimits, ObjectEnvelope};
use crate::error::{ObjectError, Result};
use crate::id::{ObjectId, ObjectKind};
use crate::pack::PackSet;
use crate::walk::{GraphSource, ObjectNode};

/// Magic at the head of every loose object file.
pub const LOOSE_MAGIC: &[u8; 8] = b"CAVSOBJ\x01";
/// Layout version of the object directory: loose objects only.
pub const STORE_FORMAT_V1: u16 = 1;
/// Layout version of a store that has packs. A build that only knows version
/// 1 would read such a store as missing every object that was packed, so the
/// version is raised the moment the first pack is written.
pub const STORE_FORMAT_V2: u16 = 2;
/// What the `info` file says ahead of the version number.
const INFO_PREFIX: &str = "cavs-object-store";
/// Bytes before the canonical object bytes in a loose file.
const LOOSE_HEADER_LEN: usize = 8 + 2 + 4;
const LOOSE_LOCKS: usize = 64;
/// How old a loose file's timestamp may get before storing its object again
/// brings it forward.
///
/// Storing an object that is already there says "this is in use", and the
/// timestamp is where a collection reads that. Saying it again a moment later
/// adds nothing, and costs a metadata write each time — on a store that sees
/// the same objects stored over and over, most of what it does. So the
/// timestamp is left alone while it is younger than this, and a collection
/// allows for it: see [`crate::gc::GcOptions::grace`].
pub(crate) const TOUCH_AFTER: Duration = Duration::from_secs(60);

/// An object, as read back out of a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub id: ObjectId,
    pub kind: ObjectKind,
    /// The canonical bytes the id was computed over.
    pub bytes: Vec<u8>,
}

impl StoredObject {
    /// Decode this object's envelope. Chunks decode to a body and no
    /// dependencies; structural objects are parsed under `limits`.
    pub fn envelope(&self, limits: DecodeLimits) -> Result<ObjectEnvelope> {
        ObjectEnvelope::decode(self.kind, &self.bytes, limits)
    }

    /// What this object depends on, without keeping the body around.
    pub fn dependencies(&self, limits: DecodeLimits) -> Result<Vec<ObjectId>> {
        Ok(self.envelope(limits)?.dependencies)
    }
}

/// Packs a store is not reading, by file name, with the reason.
pub(crate) type UnreadPacks = Vec<(String, String)>;

/// What a successful verification found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub stored_len: usize,
    pub dependencies: usize,
}

/// Outcome of sweeping a whole store.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct StoreVerifyReport {
    pub checked: u64,
    pub bytes: u64,
    /// Objects that failed, with the reason, so one bad file does not hide
    /// the rest.
    pub failures: Vec<(ObjectId, String)>,
    /// Packs the store is not reading, by file name, with the reason. Their
    /// objects are not in `checked` and not in `failures`: the store cannot
    /// say what they were.
    pub ignored_packs: Vec<(String, String)>,
}

impl StoreVerifyReport {
    pub fn is_clean(&self) -> bool {
        self.failures.is_empty() && self.ignored_packs.is_empty()
    }
}

/// Reading and writing content-addressed objects.
pub trait ObjectStore {
    /// Store `bytes` as an object of class `kind` and return its id. Storing
    /// the same object twice stores nothing new and returns the same id.
    fn put_object(&self, kind: ObjectKind, bytes: &[u8]) -> Result<ObjectId>;

    fn has_object(&self, id: &ObjectId) -> Result<bool>;

    /// Read an object. The bytes are checked against the id before they are
    /// returned, so a corrupt object is an error rather than a value.
    fn get_object(&self, id: &ObjectId) -> Result<StoredObject>;

    /// Re-read an object and confirm its bytes still hash to its id.
    fn verify_object(&self, id: &ObjectId) -> Result<VerifyResult>;
}

/// When an object's bytes are forced to the platter.
///
/// An object is named by its own hash, so a torn write is not silent
/// corruption: the next read recomputes the hash, the object fails, and it is
/// refetched or rewritten. That changes what durability has to buy. It does
/// not have to make every object survive a power cut — it has to make sure
/// that whatever *points* at an object is never published before the object
/// itself is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// fsync on [`FsObjectStore::flush`], once for the whole batch. The
    /// caller writes its objects, flushes, and only then publishes the
    /// reference that names them.
    #[default]
    OnFlush,
    /// fsync every object as it is written. Correct and slow: a transaction
    /// touching a handful of tree pages pays a platter round trip per page,
    /// which measures in tens of milliseconds where the work itself is
    /// microseconds.
    PerObject,
    /// Never fsync an object. For a store that can be rebuilt from elsewhere
    /// — a cache, a scratch import, a test. A repack, a compaction and an
    /// unpack still sync what they write before they delete what it replaces:
    /// the files they delete may have been durable, and trading those for
    /// unsynced ones is not what this setting was chosen for.
    Never,
}

/// A directory of objects.
pub struct FsObjectStore {
    pub(crate) root: PathBuf,
    pub(crate) limits: DecodeLimits,
    pub(crate) durability: Durability,
    /// Objects written since the last flush, waiting to be made durable.
    pending: Mutex<Vec<PathBuf>>,
    /// The packs this handle has read the indexes of. Replaced whole, never
    /// edited, so a reader takes one reference and works from a view that
    /// cannot change under it.
    pub(crate) packs: RwLock<Arc<PackSet>>,
    /// Held to scan the packs directory and to change what is in it, so a
    /// scan through this handle never reads a directory this handle is half
    /// way through rearranging.
    pub(crate) rescan: Mutex<()>,
    /// Orders scans against the misses that ask for them.
    pub(crate) scan_clock: AtomicU64,
    /// Counts the views of the packs this handle has had. A read loads it
    /// before it looks for a loose file and again after it has asked the
    /// packs: unchanged, the packs it asked are the ones that were there
    /// before it looked.
    pub(crate) view_epoch: AtomicU64,
    /// One repack, compaction or collection sweep at a time through this
    /// handle. A removal that ran while a pack was being rewritten would be
    /// undone by the rewrite.
    maintenance: Mutex<()>,
    /// Tombstone files appended to since the last flush.
    pub(crate) removals: Mutex<BTreeSet<PathBuf>>,
    /// Held to store an object that is already there, and to delete a loose
    /// file: the one brings the file's timestamp forward and the other reads
    /// it before deciding, and with both under the same lock neither can
    /// happen in the middle of the other. Several, chosen by id, so writers
    /// of different objects do not queue behind each other.
    loose_locks: [Mutex<()>; LOOSE_LOCKS],
    /// The layout version `info` records.
    format: AtomicU16,
}

impl FsObjectStore {
    /// Open, creating the layout if it is not there yet.
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join("loose")).map_err(io_err("create object directory"))?;
        fs::create_dir_all(root.join("tmp")).map_err(io_err("create object temp directory"))?;
        let info = root.join("info");
        let format = match fs::read(&info) {
            Ok(raw) => parse_info(&raw)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut f = fs::File::create(&info).map_err(io_err("write store info"))?;
                writeln!(f, "{INFO_PREFIX} {STORE_FORMAT_V1}")
                    .map_err(io_err("write store info"))?;
                STORE_FORMAT_V1
            }
            // A build that never read the file opened this store, so this
            // one does too.
            Err(_) => STORE_FORMAT_V1,
        };
        Ok(FsObjectStore {
            root,
            limits: DecodeLimits::DEFAULT,
            durability: Durability::default(),
            pending: Mutex::new(Vec::new()),
            // Not read yet: opening a store stays one `stat`, and a handle
            // that only ever finds its objects loose never reads an index.
            packs: RwLock::new(Arc::new(PackSet::unloaded())),
            rescan: Mutex::new(()),
            scan_clock: AtomicU64::new(0),
            view_epoch: AtomicU64::new(0),
            maintenance: Mutex::new(()),
            removals: Mutex::new(BTreeSet::new()),
            loose_locks: std::array::from_fn(|_| Mutex::new(())),
            format: AtomicU16::new(format),
        })
    }

    /// The layout version this store's `info` file recorded when this handle
    /// last read or wrote it: on opening, and whenever it publishes a pack or
    /// unpacks. Another handle may have changed the file since.
    pub fn format(&self) -> u16 {
        self.format.load(Ordering::Acquire)
    }

    /// Record that this store now needs a build that reads packs.
    ///
    /// Called before a pack is published, never after: a crash in between
    /// leaves a version 2 store with no packs, which is harmless, where the
    /// other order would leave packs an older build walks past.
    ///
    /// The answer is read from the file every time. What this handle
    /// remembers is what the file said when it last looked, and another
    /// handle may have unpacked the store and written it back to version 1
    /// since.
    pub(crate) fn require_format_v2(&self) -> Result<()> {
        if self.recorded_format()? >= STORE_FORMAT_V2 {
            return Ok(());
        }
        self.write_format(STORE_FORMAT_V2)
    }

    /// What `info` says now. A file that is not there or cannot be read is
    /// version 1, as it is to [`FsObjectStore::open`]; one written by a
    /// build newer than this is an error.
    pub(crate) fn recorded_format(&self) -> Result<u16> {
        let version = match fs::read(self.root.join("info")) {
            Ok(raw) => parse_info(&raw)?,
            Err(_) => STORE_FORMAT_V1,
        };
        self.format.store(version, Ordering::Release);
        Ok(version)
    }

    /// Replace `info` with one that records `version`, whole or not at all,
    /// and durably whatever the store's durability: what it says decides
    /// which builds may open the store.
    pub(crate) fn write_format(&self, version: u16) -> Result<()> {
        let temporary = self
            .root
            .join("tmp")
            .join(format!("info.{}", writer_suffix()));
        {
            let mut f = fs::File::create(&temporary).map_err(io_err("write store info"))?;
            writeln!(f, "{INFO_PREFIX} {version}").map_err(io_err("write store info"))?;
            sync_file(&f, "sync store info")?;
        }
        if let Err(e) = fs::rename(&temporary, self.root.join("info")) {
            let _ = fs::remove_file(&temporary);
            return Err(io_err("publish store info")(e));
        }
        sync_directory_strictly(&self.root)?;
        self.format.store(version, Ordering::Release);
        Ok(())
    }

    /// Use different decode limits, e.g. to admit payload-sized objects.
    pub fn with_limits(mut self, limits: DecodeLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    pub fn durability(&self) -> Durability {
        self.durability
    }

    /// Make every object written since the last flush durable.
    ///
    /// Call this before publishing anything that references them. Returns how
    /// many objects were forced.
    pub fn flush(&self) -> Result<usize> {
        let pending = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if matches!(self.durability, Durability::Never) {
            return Ok(0);
        }
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        let mut forced = 0usize;
        for path in &pending {
            // Write access on Windows: FlushFileBuffers refuses a read-only
            // handle with "Access is denied". Elsewhere a read handle syncs.
            match fs::OpenOptions::new()
                .read(true)
                .write(cfg!(windows))
                .open(path)
            {
                Ok(file) => {
                    file.sync_all().map_err(io_err("sync object"))?;
                    forced += 1;
                }
                // Gone since it was written — garbage collected, or another
                // process pruned it. Nothing to force.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err("open object for sync")(e)),
            }
            if let Some(parent) = path.parent() {
                directories.insert(parent.to_path_buf());
            }
        }
        // The names have to be durable too, or a surviving object could still
        // be unreachable after a crash.
        for directory in directories {
            sync_directory(&directory);
        }
        self.sync_removals()?;
        Ok(forced)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn limits(&self) -> DecodeLimits {
        self.limits
    }

    /// Two-level fan-out on the first byte, so a large store does not put a
    /// million entries in one directory.
    pub(crate) fn loose_path(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.root.join("loose").join(&hex[..2]).join(&hex[2..])
    }

    /// Store an envelope, returning its id.
    pub fn put_envelope(&self, envelope: &ObjectEnvelope) -> Result<ObjectId> {
        self.put_object(envelope.kind, &envelope.canonical_bytes())
    }

    /// Every object in the store, in id order: the loose ones and the packed
    /// ones that have not been removed, each once however many copies exist.
    ///
    /// An error while the store has a pack it cannot read. A list with that
    /// pack's objects left out would look complete, and whoever compared it
    /// with another — to mirror the store, or to prune a copy of it — would
    /// act on the difference.
    pub fn list_objects(&self) -> Result<Vec<ObjectId>> {
        let (ids, unread) = self.list_readable()?;
        match unread.into_iter().next() {
            Some((pack, reason)) => Err(ObjectError::UnreadablePack { pack, reason }),
            None => Ok(ids),
        }
    }

    /// Every object that can be read, in id order, and the packs that could
    /// not be.
    fn list_readable(&self) -> Result<(Vec<ObjectId>, UnreadPacks)> {
        let mut out = BTreeSet::new();
        self.for_each_loose(|id, _| {
            out.insert(id);
            Ok(())
        })?;
        let unread = self.packed_ids(&mut out)?;
        Ok((out.into_iter().collect(), unread))
    }

    /// Visit every loose object file, in no particular order.
    pub(crate) fn for_each_loose(
        &self,
        mut visit: impl FnMut(ObjectId, &fs::DirEntry) -> Result<()>,
    ) -> Result<()> {
        let loose = self.root.join("loose");
        let Ok(shards) = fs::read_dir(&loose) else {
            return Ok(());
        };
        for shard in shards {
            let shard = shard.map_err(io_err("scan object shard"))?;
            if !shard
                .file_type()
                .map_err(io_err("scan object shard"))?
                .is_dir()
            {
                continue;
            }
            let prefix = shard.file_name().to_string_lossy().to_string();
            for entry in fs::read_dir(shard.path()).map_err(io_err("scan object shard"))? {
                let entry = entry.map_err(io_err("scan object shard"))?;
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(id) = ObjectId::parse_hex(&format!("{prefix}{name}")) {
                    visit(id, &entry)?;
                }
            }
        }
        Ok(())
    }

    pub fn object_count(&self) -> Result<u64> {
        Ok(self.list_objects()?.len() as u64)
    }

    /// Verify every object in the store, collecting failures rather than
    /// stopping at the first one.
    pub fn verify_all(&self) -> Result<StoreVerifyReport> {
        let mut report = StoreVerifyReport::default();
        let (ids, unread) = self.list_readable()?;
        report.ignored_packs = unread;
        for id in ids {
            match self.verify_object(&id) {
                Ok(ok) => {
                    report.checked += 1;
                    report.bytes += ok.stored_len as u64;
                }
                Err(e) => report.failures.push((id, e.to_string())),
            }
        }
        Ok(report)
    }

    /// The promise log for this store.
    pub fn promises(&self) -> Result<crate::promise::Promises> {
        crate::promise::Promises::open(&self.root)
    }

    /// What this store can say about an object: here, promised, or missing.
    ///
    /// The distinction is the whole point. A metadata-only clone is full of
    /// objects that are not here, and calling that corruption would make every
    /// such clone permanently unhealthy.
    pub fn presence(&self, id: &ObjectId) -> Result<crate::promise::ObjectPresence> {
        if self.has_object(id)? {
            return Ok(crate::promise::ObjectPresence::Local);
        }
        match self.promises()?.read()?.remote_for(id) {
            Some(remote) => Ok(crate::promise::ObjectPresence::Promised {
                remote: remote.to_string(),
            }),
            None => Ok(crate::promise::ObjectPresence::Missing),
        }
    }

    /// When an object was written, or `None` when the platform does not say.
    ///
    /// Used by collection to keep anything young: an object written a moment
    /// ago may belong to a transaction that has not published its reference
    /// yet, and to a mark-and-sweep that is indistinguishable from garbage.
    ///
    /// A loose copy answers with its own timestamp, which storing the object
    /// again refreshes. An object that is only packed answers with its pack's,
    /// which is never older than the moment any object in it was last stored.
    ///
    /// A pack's timestamp is read from the file its name points at now. A
    /// pack can be published again under the name it had, with a younger
    /// timestamp, when an object in it is stored again and repacked; so the
    /// packs directory is looked at before a pack answers, and that costs one
    /// `stat` more than a read does.
    pub fn object_written_at(&self, id: &ObjectId) -> Result<Option<SystemTime>> {
        let path = self.loose_path(id);
        Ok(self
            .read_through(
                true,
                || match fs::metadata(&path) {
                    Ok(metadata) => Ok(Some(metadata.modified().ok())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(io_err("stat object")(e)),
                },
                |packs| Ok(packs.written_at(id)),
            )?
            .flatten())
    }

    /// Delete an object. Returns whether it was there.
    ///
    /// The loose copy is unlinked and every pack that holds the object records
    /// a tombstone for it; the bytes leave a pack when it is next compacted.
    /// A tombstone is made durable the way an object is: at once under
    /// [`Durability::PerObject`], on [`FsObjectStore::flush`] otherwise. One
    /// that a crash loses brings back an object nothing refers to, which the
    /// next collection removes again.
    ///
    /// Refused with [`ObjectError::UnreadablePack`] while the store has a
    /// pack it cannot read: nothing is deleted from a store that cannot say
    /// what it holds.
    ///
    /// This waits for a repack, a compaction, an unpack or a collection
    /// running through the same handle to finish, however long that takes. It
    /// has to: each of those copies objects from one place to another and
    /// then deletes the place they were, and a removal that landed in between
    /// would be recorded against a copy that is about to be thrown away,
    /// leaving the object in the other.
    pub fn remove_object(&self, id: &ObjectId) -> Result<bool> {
        let _maintenance = self.maintenance();
        self.remove_object_unguarded(id)
    }

    /// Is a repack, a compaction, an unpack, a collection or a removal
    /// running through this handle right now?
    #[cfg(test)]
    pub(crate) fn maintenance_is_running(&self) -> bool {
        self.maintenance.try_lock().is_err()
    }

    /// Wait for whatever maintenance is running through this handle, and
    /// keep any other from starting until the guard is dropped.
    pub(crate) fn maintenance(&self) -> MutexGuard<'_, ()> {
        self.maintenance.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Delete an object unless it was stored after `cutoff`. `None` means it
    /// was, and is still there; otherwise as [`FsObjectStore::remove_object`].
    /// For a caller that already holds [`FsObjectStore::maintenance`].
    ///
    /// The loose file is judged and deleted under the lock a writer holds to
    /// store the object again, and the packed copies are only buried once it
    /// has been judged stale. So a writer through this handle comes either
    /// before the judgement or after the deletion. After it, the object is
    /// written to a new file this never touches. Before it, the file shows
    /// whatever timestamp the writer left — and a writer leaves a timestamp
    /// that is less than [`TOUCH_AFTER`] old as it finds it. A cutoff that
    /// allows for that, as a collection's does for any grace other than
    /// zero, then sees the file as fresh. One that does not — a grace of
    /// zero — can see a file stored again a moment ago as stale, and delete
    /// it: a grace of zero protects nothing stored during the sweep.
    pub(crate) fn remove_object_unless_written_since(
        &self,
        id: &ObjectId,
        cutoff: SystemTime,
    ) -> Result<Option<bool>> {
        // Before anything is deleted: a pack that cannot be read may hold
        // the reference that keeps this object.
        self.sound_packs()?;
        let loose = self.remove_loose_if(id, |written| written.is_some_and(|w| w <= cutoff))?;
        if loose == Taken::StoredAgain {
            return Ok(None);
        }
        let packed = self.tombstone_packed(id)?;
        Ok(Some(packed || loose == Taken::Removed))
    }

    /// Delete an object's loose file if `stale` says so of its timestamp.
    ///
    /// The file stays where it is while it is judged: there is no moment at
    /// which an object that is kept cannot be read, and no crash that leaves
    /// it somewhere a reader does not look. What keeps the judgement honest
    /// is the lock — a writer storing the object again holds the same one
    /// while it brings the timestamp forward, and while it gives a new file
    /// the object's name. So it does either before the timestamp is read
    /// here, and the file is then seen to be fresh, or after the file is
    /// gone, and then what it leaves is a file this never looked at.
    ///
    /// That holds between the users of one handle, and only there: the lock
    /// is the handle's. A writer through another handle, or in another
    /// process, is kept apart from this only by the order of the system
    /// calls, and can bring the timestamp forward in the instant between its
    /// being read here and the file being deleted. For an object that was
    /// young anyway the grace period has already kept it. For an old object
    /// nothing refers to, that write was the only sign it is wanted again,
    /// and it is lost: the writer is told the object is stored, and the file
    /// is gone. A store collected through one handle while objects are
    /// stored through another can lose an object that way; one handle
    /// cannot.
    pub(crate) fn remove_loose_if(
        &self,
        id: &ObjectId,
        stale: impl Fn(Option<SystemTime>) -> bool,
    ) -> Result<Taken> {
        let path = self.loose_path(id);
        let _held = self.loose_lock(id);
        let written = match fs::metadata(&path) {
            Ok(metadata) => metadata.modified().ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Taken::Gone),
            Err(e) => return Err(io_err("stat object")(e)),
        };
        if !stale(written) {
            return Ok(Taken::StoredAgain);
        }
        match fs::remove_file(&path) {
            Ok(()) => Ok(Taken::Removed),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Taken::Gone),
            Err(e) => Err(io_err("remove object")(e)),
        }
    }

    fn loose_lock(&self, id: &ObjectId) -> MutexGuard<'_, ()> {
        self.loose_locks[id.digest[1] as usize % LOOSE_LOCKS]
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// [`FsObjectStore::remove_object`] for a caller that already holds
    /// [`FsObjectStore::maintenance`].
    pub(crate) fn remove_object_unguarded(&self, id: &ObjectId) -> Result<bool> {
        let packed = self.tombstone_packed(id)?;
        let path = self.loose_path(id);
        let _held = self.loose_lock(id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(packed),
            Err(e) => Err(io_err("remove object")(e)),
        }
    }

    /// Is this object already stored loose? If it is, its timestamp is
    /// brought forward to now, unless it is recent already.
    ///
    /// The file is judged by its length. A loose file is a fixed header and
    /// the object's bytes, so the length it must have is known from the
    /// bytes in hand, and one `stat` tells a file of that length from the two
    /// things a write cut short by a crash leaves under the right name: an
    /// empty file, and one that stops part way. Those are not taken for the
    /// object, and the caller writes it afresh. A file of the right length
    /// with the wrong bytes in it is not looked for here — that would be
    /// reading every object stored twice — and is found by a read, which
    /// checks every object against its id, and by `verify_all`.
    fn refresh_loose(&self, id: &ObjectId, bytes: &[u8]) -> bool {
        let _held = self.loose_lock(id);
        self.refresh_loose_held(id, bytes)
    }

    /// [`FsObjectStore::refresh_loose`] for a caller that holds the object's
    /// lock already.
    fn refresh_loose_held(&self, id: &ObjectId, bytes: &[u8]) -> bool {
        let path = self.loose_path(id);
        let Ok(metadata) = fs::metadata(&path) else {
            return false;
        };
        if !metadata.is_file() || metadata.len() != (LOOSE_HEADER_LEN + bytes.len()) as u64 {
            return false;
        }
        // A timestamp ahead of the clock is as fresh as one can be.
        let now = SystemTime::now();
        let recent = metadata.modified().is_ok_and(|written| {
            now.duration_since(written)
                .map_or(true, |age| age < TOUCH_AFTER)
        });
        if !recent {
            // Best effort: an object that could not be touched is still
            // stored.
            let _ = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(now));
        }
        true
    }

    /// Write an object's loose file, replacing whatever has that name.
    ///
    /// The file is written under a name of its own and gets the object's
    /// under the lock a remover judges and deletes under. Without that, a
    /// file that replaces one which did not read could arrive between a
    /// remover's look at the old file and its delete, and be the one deleted.
    /// `sync` forces the bytes down before the file gets its name.
    pub(crate) fn write_loose(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        bytes: &[u8],
        sync: bool,
    ) -> Result<PathBuf> {
        let tmp = self.write_temporary(id, kind, bytes, None, sync)?;
        let _held = self.loose_lock(id);
        self.name_loose(&tmp, id, bytes)
    }

    /// Give an object that is leaving a pack a loose file dated `stored`,
    /// unless it has a loose file that reads. Says whether it wrote one.
    ///
    /// A file that is already there is the newer statement about the object:
    /// someone stored it again, perhaps a moment ago, and a file carrying the
    /// pack's age put in its place would make an object that is about to be
    /// referenced look like one nobody has wanted for as long as the pack is
    /// old. So the look and the write are one step under the object's lock.
    pub(crate) fn restore_loose(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        bytes: &[u8],
        stored: Option<SystemTime>,
    ) -> Result<(PathBuf, bool)> {
        let tmp = self.write_temporary(id, kind, bytes, stored, false)?;
        let path = self.loose_path(id);
        let _held = self.loose_lock(id);
        // A link, not a rename: it fails when the name is taken, where a
        // rename would replace whatever another process had just put there.
        // The lock only keeps this handle's writers out.
        match fs::hard_link(&tmp, &path) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
                return Ok((path, true));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if matches!(self.get_loose(id), Ok(Some(_))) {
                    let _ = fs::remove_file(&tmp);
                    return Ok((path, false));
                }
            }
            // A filesystem without links. The look and the rename are then
            // two steps to another process, and one to this handle.
            Err(_) => {
                if matches!(self.get_loose(id), Ok(Some(_))) {
                    let _ = fs::remove_file(&tmp);
                    return Ok((path, false));
                }
            }
        }
        // Something is there that does not read. Its bytes are worth
        // nothing, but its timestamp may be the only record that the object
        // was stored again after it was packed — storing an object takes a
        // file of the right length for the object and only brings its
        // timestamp forward. The file put in its place keeps the younger of
        // the two dates.
        let damaged = fs::metadata(&path).and_then(|found| found.modified()).ok();
        if let Some(younger) = damaged.filter(|found| stored.is_none_or(|stored| *found > stored)) {
            let _ = fs::OpenOptions::new()
                .write(true)
                .open(&tmp)
                .and_then(|file| file.set_modified(younger));
        }
        self.name_loose(&tmp, id, bytes).map(|path| (path, true))
    }

    /// An object's bytes in a file under `tmp/`, ready to be given its name.
    fn write_temporary(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        bytes: &[u8],
        stored: Option<SystemTime>,
        sync: bool,
    ) -> Result<PathBuf> {
        if let Some(parent) = self.loose_path(id).parent() {
            fs::create_dir_all(parent).map_err(io_err("create object shard"))?;
        }
        let tmp = self
            .root
            .join("tmp")
            .join(format!("{}.{}", id.to_hex(), writer_suffix()));
        let written = (|| {
            let mut f = fs::File::create(&tmp).map_err(io_err("create temporary object"))?;
            f.write_all(&loose_header(kind))
                .map_err(io_err("write object"))?;
            f.write_all(bytes).map_err(io_err("write object"))?;
            if let Some(stored) = stored {
                let _ = f.set_modified(stored);
            }
            if sync {
                sync_file(&f, "sync object")?;
            }
            Ok(())
        })();
        match written {
            Ok(()) => Ok(tmp),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                Err(e)
            }
        }
    }

    /// Give a temporary file its object's name. The caller holds the
    /// object's lock.
    fn name_loose(&self, tmp: &Path, id: &ObjectId, bytes: &[u8]) -> Result<PathBuf> {
        let path = self.loose_path(id);
        match fs::rename(tmp, &path) {
            Ok(()) => Ok(path),
            Err(e) => {
                let _ = fs::remove_file(tmp);
                // A concurrent writer that got there first stored the same
                // bytes, by definition — the name is the hash. But only if
                // what is there now is a file of this object's length, and
                // not what this write was sent to replace.
                if self.refresh_loose_held(id, bytes) {
                    Ok(path)
                } else {
                    Err(io_err("publish object")(e))
                }
            }
        }
    }

    /// Read the raw file for an object, header included.
    pub(crate) fn read_loose(&self, id: &ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>> {
        let path = self.loose_path(id);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err("read object")(e)),
        };
        if raw.len() < LOOSE_HEADER_LEN {
            return Err(ObjectError::Truncated("loose object header"));
        }
        if &raw[..8] != LOOSE_MAGIC {
            return Err(ObjectError::Corrupt(format!(
                "object {id} has a bad file header"
            )));
        }
        let version = u16::from_le_bytes([raw[8], raw[9]]);
        if version != STORE_FORMAT_V1 {
            return Err(ObjectError::UnsupportedFormat(version));
        }
        let tag = u32::from_le_bytes([raw[10], raw[11], raw[12], raw[13]]);
        let kind = ObjectKind::from_tag(tag).ok_or(ObjectError::UnknownKind(tag))?;
        Ok(Some((kind, raw[LOOSE_HEADER_LEN..].to_vec())))
    }

    /// An object's loose copy, checked against its id. `None` when there is
    /// no loose file.
    pub(crate) fn get_loose(&self, id: &ObjectId) -> Result<Option<StoredObject>> {
        let Some((kind, bytes)) = self.read_loose(id)? else {
            return Ok(None);
        };
        let actual = ObjectId::compute(kind, &bytes);
        if actual != *id {
            return Err(ObjectError::IdMismatch {
                expected: id.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(Some(StoredObject {
            id: *id,
            kind,
            bytes,
        }))
    }

    /// What the graph needs to know about an object's loose copy.
    fn lookup_loose(&self, id: &ObjectId) -> Result<Option<ObjectNode>> {
        let path = self.loose_path(id);
        let mut file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err("open object")(e)),
        };
        let stored_len = file
            .metadata()
            .map_err(io_err("stat object"))?
            .len()
            .saturating_sub(LOOSE_HEADER_LEN as u64);

        let mut header = [0u8; LOOSE_HEADER_LEN];
        file.read_exact(&mut header)
            .map_err(|_| ObjectError::Truncated("loose object header"))?;
        if &header[..8] != LOOSE_MAGIC {
            return Err(ObjectError::Corrupt(format!(
                "object {id} has a bad file header"
            )));
        }
        let version = u16::from_le_bytes([header[8], header[9]]);
        if version != STORE_FORMAT_V1 {
            return Err(ObjectError::UnsupportedFormat(version));
        }
        let tag = u32::from_le_bytes([header[10], header[11], header[12], header[13]]);
        let kind = ObjectKind::from_tag(tag).ok_or(ObjectError::UnknownKind(tag))?;

        let dependencies = if kind.is_payload() {
            Vec::new()
        } else {
            let mut bytes = Vec::with_capacity(stored_len as usize);
            file.read_to_end(&mut bytes)
                .map_err(io_err("read object"))?;
            ObjectEnvelope::decode(kind, &bytes, self.limits)?.dependencies
        };

        Ok(Some(ObjectNode {
            id: *id,
            kind,
            stored_len,
            dependencies,
        }))
    }
}

/// What became of a loose file something tried to delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    Removed,
    /// There was no loose file.
    Gone,
    /// The object was stored again, and its file is still there.
    StoredAgain,
}

/// A name no other writer of a temporary file can be using right now.
///
/// The process id alone is not that: two threads of one process storing the
/// same object at once — a server answering two pushes, an agent running two
/// tools — would both write `<id>.<pid>`, and one would publish the file while
/// the other was still truncating and refilling it. The counter tells the
/// writers of one process apart; the process id, the processes.
pub(crate) fn writer_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

impl ObjectStore for FsObjectStore {
    fn put_object(&self, kind: ObjectKind, bytes: &[u8]) -> Result<ObjectId> {
        let max = self.limits.max_len_for(kind);
        if bytes.len() > max {
            return Err(ObjectError::TooLarge {
                what: "object",
                len: bytes.len(),
                max,
            });
        }
        let id = ObjectId::compute(kind, bytes);
        // Idempotent: the same object is the same file, so a second write has
        // no bytes to store. It does have something to say: whoever stores an
        // object is about to reference it, and collection tells a transaction
        // in flight from garbage by how recently its objects were written. So
        // the file's timestamp is brought forward if it is not recent — best
        // effort, because an object that could not be touched is still
        // stored. The whole of it is one `stat` in the usual case: a store
        // is handed objects it already has all the time.
        if self.refresh_loose(&id, bytes) {
            return Ok(id);
        }
        // Only the loose file is consulted. An object that is already in a
        // pack is written loose again all the same, and not only for the
        // timestamp, which a pack shares with everything in it. A pack is
        // something a collection may be burying this object in at this
        // moment, through another handle or another process; a loose file
        // this write made is the one copy nothing else has a claim on.
        let path = self.write_loose(&id, kind, bytes, self.durability == Durability::PerObject)?;
        if self.durability == Durability::OnFlush {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(path);
        }
        Ok(id)
    }

    fn has_object(&self, id: &ObjectId) -> Result<bool> {
        let path = self.loose_path(id);
        Ok(self
            .read_through(
                false,
                || Ok(path.exists().then_some(())),
                |packs| Ok(packs.holds(id).then_some(())),
            )?
            .is_some())
    }

    fn get_object(&self, id: &ObjectId) -> Result<StoredObject> {
        // A loose copy that does not read is not the last word while a pack
        // holds the object too. A second write of a packed object leaves
        // exactly that, when the power goes before it is flushed: a file
        // under the right name with nothing sound in it, in front of a copy
        // that was durable all along.
        self.read_through(false, || self.get_loose(id), |packs| packs.read(id))?
            .ok_or_else(|| ObjectError::NotFound(id.to_hex()))
    }

    fn verify_object(&self, id: &ObjectId) -> Result<VerifyResult> {
        let object = self.get_object(id)?;
        // Reading the envelope back is part of verification: bytes that hash
        // correctly can still be structurally undecodable if they were
        // written by a broken producer.
        let envelope = object.envelope(self.limits)?;
        Ok(VerifyResult {
            id: object.id,
            kind: object.kind,
            stored_len: object.bytes.len(),
            dependencies: envelope.dependencies.len(),
        })
    }
}

/// Answering graph questions straight off the filesystem.
///
/// A payload object is resolved from its 14-byte header and the file's size:
/// a chunk has no dependencies by construction, so reading megabytes of it to
/// learn that would be waste. Only a structural object is read in full, and
/// only structural objects are ever large in count rather than in bytes.
///
/// A packed object is cheaper still: its class and size are in the pack's
/// index, already in memory, so a packed chunk is resolved without touching
/// the disk at all.
impl GraphSource for FsObjectStore {
    fn lookup(&self, id: &ObjectId) -> Result<Option<ObjectNode>> {
        // As for a read: a loose copy that cannot be made sense of does not
        // hide a packed one that can.
        self.read_through(
            false,
            || {
                Ok(self.lookup_loose(id)?.map(|node| {
                    // A payload's loose file was not read past its header,
                    // so its size is only what the file happens to measure.
                    // A pack that holds the object too knows the size for a
                    // fact, and asking it touches no disk.
                    if node.kind.is_payload() {
                        self.packed_node_if_known(id).unwrap_or(node)
                    } else {
                        node
                    }
                }))
            },
            |packs| packs.node(id, self.limits),
        )
    }
}

pub(crate) fn io_err(what: &'static str) -> impl Fn(std::io::Error) -> ObjectError {
    move |source| ObjectError::Io { what, source }
}

/// The bytes ahead of an object's canonical bytes in its loose file.
fn loose_header(kind: ObjectKind) -> [u8; LOOSE_HEADER_LEN] {
    let mut header = [0u8; LOOSE_HEADER_LEN];
    header[..8].copy_from_slice(LOOSE_MAGIC);
    header[8..10].copy_from_slice(&STORE_FORMAT_V1.to_le_bytes());
    header[10..].copy_from_slice(&kind.tag().to_le_bytes());
    header
}

/// Make the names in a directory durable, where the platform can. Windows
/// will not open a directory this way, and there the error is the answer.
pub(crate) fn sync_directory(directory: &Path) {
    if let Ok(handle) = fs::File::open(directory) {
        let _ = handle.sync_all();
    }
}

/// Force a file's bytes down, for a caller about to delete what the file
/// replaces.
pub(crate) fn sync_file(file: &fs::File, what: &'static str) -> Result<()> {
    #[cfg(test)]
    sync_probe::count();
    file.sync_all().map_err(io_err(what))
}

/// Make the names in a directory durable, and say so if that failed: the
/// caller is about to delete what those names replace.
///
/// Windows has no way to ask this of a directory, and renames there are
/// recorded by the filesystem's own journal; nothing is done and nothing is
/// reported.
pub(crate) fn sync_directory_strictly(directory: &Path) -> Result<()> {
    #[cfg(test)]
    if sync_probe::directory_sync_fails() {
        return Err(io_err("sync directory")(std::io::Error::other(
            "a test asked for this failure",
        )));
    }
    #[cfg(unix)]
    fs::File::open(directory)
        .and_then(|handle| handle.sync_all())
        .map_err(io_err("sync directory"))?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

/// Lets a test see the syncs a repack makes, and refuse one.
#[cfg(test)]
pub(crate) mod sync_probe {
    use std::cell::Cell;

    thread_local! {
        static SYNCS: Cell<u64> = const { Cell::new(0) };
        static FAIL_DIRECTORY_SYNCS: Cell<bool> = const { Cell::new(false) };
    }

    pub(crate) fn count() {
        SYNCS.with(|syncs| syncs.set(syncs.get() + 1));
    }

    /// File syncs made on this thread so far.
    pub(crate) fn syncs() -> u64 {
        SYNCS.with(|syncs| syncs.get())
    }

    pub(crate) fn fail_directory_syncs(fail: bool) {
        FAIL_DIRECTORY_SYNCS.with(|flag| flag.set(fail));
    }

    pub(crate) fn directory_sync_fails() -> bool {
        FAIL_DIRECTORY_SYNCS.with(|flag| flag.get())
    }
}

/// Read the layout version out of an `info` file.
///
/// The first build of this store wrote the file and never read it, so nothing
/// it could have been left holding — nothing at all after a crash, a run of
/// zeros, a line someone added — may stop a store from opening now. Only a
/// first line that is exactly the prefix and a number of 2 or more is taken
/// at its word: that is a line only a build that reads packs writes, and it
/// writes it whole. A number this build does not know is then refused rather
/// than guessed at — reading a newer layout as an older one is how objects
/// that are there get reported missing.
fn parse_info(raw: &[u8]) -> Result<u16> {
    let text = String::from_utf8_lossy(raw);
    let version = text
        .lines()
        .next()
        .and_then(|line| line.trim_end().strip_prefix(INFO_PREFIX))
        .and_then(|rest| rest.strip_prefix(' '))
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .map(|digits| digits.parse::<u64>().unwrap_or(u64::MAX));
    match version {
        Some(version) if version == STORE_FORMAT_V2 as u64 => Ok(STORE_FORMAT_V2),
        Some(version) if version > STORE_FORMAT_V2 as u64 => Err(ObjectError::UnsupportedFormat(
            u16::try_from(version).unwrap_or(u16::MAX),
        )),
        _ => Ok(STORE_FORMAT_V1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, FsObjectStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path().join("objects")).unwrap();
        (dir, store)
    }

    /// The first build wrote `info` and never read it, so whatever it may
    /// have been left holding has to open as the store it always was.
    #[test]
    fn only_a_whole_line_from_a_newer_build_is_taken_as_a_newer_format() {
        for content in [
            &b""[..],
            b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
            b"cavs-object-store",
            b"cavs-object-store ",
            b"cavs-object-store 1",
            b"cavs-object-store 1\n",
            b"cavs-object-store 1 \n# a note someone left\n",
            b"cavs-object-store 0\n",
            b"cavs-object-store two\n",
            b"cavs-object-store 2x\n",
            b"cavs-object-store  2\n",
            b"something else 2\n",
            b"garbage\n",
            b"\xff\xfe\x00",
        ] {
            assert_eq!(
                parse_info(content).unwrap(),
                STORE_FORMAT_V1,
                "{:?}",
                String::from_utf8_lossy(content)
            );
        }
        for content in [
            &b"cavs-object-store 2"[..],
            b"cavs-object-store 2\n",
            b"cavs-object-store 2\r\n",
            b"cavs-object-store 2\nwhatever a later build adds\n",
        ] {
            assert_eq!(parse_info(content).unwrap(), STORE_FORMAT_V2);
        }
        for (content, version) in [
            (&b"cavs-object-store 3\n"[..], 3),
            (b"cavs-object-store 65535\n", u16::MAX),
            (b"cavs-object-store 99999999999999999999999\n", u16::MAX),
        ] {
            assert!(matches!(
                parse_info(content),
                Err(ObjectError::UnsupportedFormat(found)) if found == version
            ));
        }
    }

    #[test]
    fn put_then_get_round_trips() {
        let (_dir, store) = store();
        let env = ObjectEnvelope::leaf(ObjectKind::Tree, b"tree body".to_vec()).unwrap();
        let id = store.put_envelope(&env).unwrap();
        assert_eq!(id, env.id());
        assert!(store.has_object(&id).unwrap());
        let got = store.get_object(&id).unwrap();
        assert_eq!(got.kind, ObjectKind::Tree);
        assert_eq!(got.envelope(DecodeLimits::DEFAULT).unwrap(), env);
    }

    #[test]
    fn writing_twice_stores_one_object() {
        let (_dir, store) = store();
        let a = store.put_object(ObjectKind::Commit, b"same").unwrap();
        let b = store.put_object(ObjectKind::Commit, b"same").unwrap();
        assert_eq!(a, b);
        assert_eq!(store.object_count().unwrap(), 1);
    }

    #[test]
    fn the_same_bytes_under_two_kinds_are_two_objects() {
        let (_dir, store) = store();
        let tree = store.put_object(ObjectKind::Tree, b"bytes").unwrap();
        let commit = store.put_object(ObjectKind::Commit, b"bytes").unwrap();
        assert_ne!(tree, commit);
        assert_eq!(store.object_count().unwrap(), 2);
        assert_eq!(store.get_object(&tree).unwrap().kind, ObjectKind::Tree);
        assert_eq!(store.get_object(&commit).unwrap().kind, ObjectKind::Commit);
    }

    #[test]
    fn a_missing_object_is_not_found() {
        let (_dir, store) = store();
        let ghost = ObjectId::from_blake3([3; 32]);
        assert!(!store.has_object(&ghost).unwrap());
        assert!(matches!(
            store.get_object(&ghost),
            Err(ObjectError::NotFound(_))
        ));
    }

    /// A corrupt object must never reach the caller as a value.
    #[test]
    fn flipping_a_byte_on_disk_is_caught() {
        let (_dir, store) = store();
        let id = store
            .put_object(ObjectKind::Chunk, b"payload that will rot")
            .unwrap();
        let path = store.loose_path(&id);
        let mut raw = fs::read(&path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xff;
        fs::write(&path, &raw).unwrap();

        assert!(matches!(
            store.get_object(&id),
            Err(ObjectError::IdMismatch { .. })
        ));
        assert!(store.verify_object(&id).is_err());
        let report = store.verify_all().unwrap();
        assert!(!report.is_clean());
        assert_eq!(report.failures.len(), 1);
    }

    /// Rewriting the kind byte in the header cannot make the store hand back
    /// an object under a class it was not hashed as.
    #[test]
    fn rewriting_the_stored_kind_is_caught() {
        let (_dir, store) = store();
        let id = store.put_object(ObjectKind::Tree, b"x").unwrap();
        let path = store.loose_path(&id);
        let mut raw = fs::read(&path).unwrap();
        raw[10..14].copy_from_slice(&ObjectKind::Commit.tag().to_le_bytes());
        fs::write(&path, &raw).unwrap();
        assert!(matches!(
            store.get_object(&id),
            Err(ObjectError::IdMismatch { .. })
        ));
    }

    #[test]
    fn verify_reports_the_dependency_count() {
        let (_dir, store) = store();
        let env = ObjectEnvelope::new(
            ObjectKind::Commit,
            vec![
                ObjectId::from_blake3([1; 32]),
                ObjectId::from_blake3([2; 32]),
            ],
            b"body".to_vec(),
        )
        .unwrap();
        let id = store.put_envelope(&env).unwrap();
        let result = store.verify_object(&id).unwrap();
        assert_eq!(result.dependencies, 2);
        assert_eq!(result.kind, ObjectKind::Commit);
    }

    #[test]
    fn listing_is_id_ordered_and_complete() {
        let (_dir, store) = store();
        let mut expected: Vec<ObjectId> = (0..32u8)
            .map(|i| store.put_object(ObjectKind::Tree, &[i]).unwrap())
            .collect();
        expected.sort();
        assert_eq!(store.list_objects().unwrap(), expected);
    }

    #[test]
    fn removal_is_reported_once() {
        let (_dir, store) = store();
        let id = store.put_object(ObjectKind::Tree, b"gone").unwrap();
        assert!(store.remove_object(&id).unwrap());
        assert!(!store.remove_object(&id).unwrap());
        assert!(!store.has_object(&id).unwrap());
    }

    #[test]
    fn reopening_sees_what_was_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("objects");
        let id = {
            let store = FsObjectStore::open(&path).unwrap();
            store.put_object(ObjectKind::Tree, b"durable").unwrap()
        };
        let reopened = FsObjectStore::open(&path).unwrap();
        assert!(reopened.has_object(&id).unwrap());
        assert_eq!(reopened.get_object(&id).unwrap().bytes, b"durable");
    }

    /// A crash between the temporary write and the rename leaves a stray file
    /// in tmp/, never a half-written object under its final name.
    #[test]
    fn flushing_forces_what_was_written() {
        let (_dir, store) = store();
        assert_eq!(store.durability(), Durability::OnFlush);
        let a = store.put_object(ObjectKind::Tree, b"one").unwrap();
        let b = store.put_object(ObjectKind::Tree, b"two").unwrap();
        assert_eq!(store.flush().unwrap(), 2);
        // A second flush has nothing left to force.
        assert_eq!(store.flush().unwrap(), 0);
        assert!(store.has_object(&a).unwrap());
        assert!(store.has_object(&b).unwrap());
    }

    #[test]
    fn flushing_tolerates_an_object_that_went_away() {
        let (_dir, store) = store();
        let id = store.put_object(ObjectKind::Tree, b"transient").unwrap();
        assert!(store.remove_object(&id).unwrap());
        assert_eq!(store.flush().unwrap(), 0);
    }

    #[test]
    fn a_store_that_never_syncs_still_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path().join("objects"))
            .unwrap()
            .with_durability(Durability::Never);
        let id = store.put_object(ObjectKind::Tree, b"scratch").unwrap();
        assert_eq!(store.flush().unwrap(), 0);
        assert_eq!(store.get_object(&id).unwrap().bytes, b"scratch");
    }

    /// Many threads of one process storing the same object while others read
    /// it: every write succeeds, and a reader that finds the object finds it
    /// whole — never a file another writer is still filling.
    #[test]
    fn concurrent_writers_in_one_process_never_publish_a_torn_object() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let (_dir, store) = store();
        let torn = AtomicUsize::new(0);
        for round in 0..16u8 {
            let mut bytes = vec![7u8; 512 * 1024];
            bytes[0] = round;
            let id = ObjectId::compute(ObjectKind::Tree, &bytes);
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        while !done.load(Ordering::Acquire) {
                            if store.has_object(&id).unwrap() {
                                match store.get_object(&id) {
                                    Ok(object) if object.bytes == bytes => {}
                                    _ => {
                                        torn.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                    });
                }
                let writers: Vec<_> = (0..16)
                    .map(|_| scope.spawn(|| store.put_object(ObjectKind::Tree, &bytes).unwrap()))
                    .collect();
                for writer in writers {
                    assert_eq!(writer.join().unwrap(), id);
                }
                done.store(true, Ordering::Release);
            });
            assert_eq!(store.get_object(&id).unwrap().bytes, bytes);
        }
        assert_eq!(
            torn.load(Ordering::Relaxed),
            0,
            "a reader saw a torn object"
        );
        // And every writer cleaned up after itself.
        assert_eq!(fs::read_dir(store.root().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn a_stray_temporary_is_not_an_object() {
        let (_dir, store) = store();
        fs::write(store.root().join("tmp").join("half-written"), b"garbage").unwrap();
        assert_eq!(store.object_count().unwrap(), 0);
        assert!(store.verify_all().unwrap().is_clean());
    }
}
