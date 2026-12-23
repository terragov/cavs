//! Where objects live on disk.
//!
//! An object store is a directory. Each object is one file named by its id,
//! carrying a short header that records its class, so the store describes
//! itself: presence is a `stat`, identity is recomputable from the bytes, and
//! there is no separate index that could disagree with what is actually there.
//!
//! Writes are atomic and idempotent. An object is written to a temporary file,
//! fsynced and renamed into place; storing the same object twice leaves one
//! file and costs one rename. A reader never sees a half-written object, and a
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
use std::time::SystemTime;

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
    /// the same object twice is a no-op that returns the same id.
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
    /// Never fsync. For a store that can be rebuilt from elsewhere — a cache,
    /// a scratch import, a test.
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
    /// One repack, compaction or collection sweep at a time through this
    /// handle. A removal that ran while a pack was being rewritten would be
    /// undone by the rewrite.
    maintenance: Mutex<()>,
    /// Tombstone files appended to since the last flush.
    pub(crate) removals: Mutex<BTreeSet<PathBuf>>,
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
            Err(e) => return Err(io_err("read store info")(e)),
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
            maintenance: Mutex::new(()),
            removals: Mutex::new(BTreeSet::new()),
            format: AtomicU16::new(format),
        })
    }

    /// The layout version this store's `info` file records.
    pub fn format(&self) -> u16 {
        self.format.load(Ordering::Acquire)
    }

    /// Record that this store now needs a build that reads packs.
    ///
    /// Called before the first pack is published, never after: a crash in
    /// between leaves a version 2 store with no packs, which is harmless,
    /// where the other order would leave packs an older build walks past.
    pub(crate) fn require_format_v2(&self) -> Result<()> {
        if self.format() >= STORE_FORMAT_V2 {
            return Ok(());
        }
        let temporary = self
            .root
            .join("tmp")
            .join(format!("info.{}", writer_suffix()));
        {
            let mut f = fs::File::create(&temporary).map_err(io_err("write store info"))?;
            writeln!(f, "{INFO_PREFIX} {STORE_FORMAT_V2}").map_err(io_err("write store info"))?;
            if self.durability != Durability::Never {
                f.sync_all().map_err(io_err("sync store info"))?;
            }
        }
        if let Err(e) = fs::rename(&temporary, self.root.join("info")) {
            let _ = fs::remove_file(&temporary);
            return Err(io_err("publish store info")(e));
        }
        if self.durability != Durability::Never {
            sync_directory(&self.root);
        }
        self.format.store(STORE_FORMAT_V2, Ordering::Release);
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
    pub fn list_objects(&self) -> Result<Vec<ObjectId>> {
        let mut out = BTreeSet::new();
        self.for_each_loose(|id, _| {
            out.insert(id);
            Ok(())
        })?;
        self.packed_ids(&mut out)?;
        Ok(out.into_iter().collect())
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
        let ids = self.list_objects()?;
        report.ignored_packs = self.packs_cached()?.ignored().to_vec();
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
    pub fn object_written_at(&self, id: &ObjectId) -> Result<Option<SystemTime>> {
        match fs::metadata(self.loose_path(id)) {
            Ok(metadata) => Ok(metadata.modified().ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.packed_written_at(id),
            Err(e) => Err(io_err("stat object")(e)),
        }
    }

    /// Delete an object. Returns whether it was there.
    ///
    /// The loose copy is unlinked and every pack that holds the object records
    /// a tombstone for it; the bytes leave a pack when it is next compacted.
    /// A tombstone is made durable the way an object is: at once under
    /// [`Durability::PerObject`], on [`FsObjectStore::flush`] otherwise. One
    /// that a crash loses brings back an object nothing refers to, which the
    /// next collection removes again.
    pub fn remove_object(&self, id: &ObjectId) -> Result<bool> {
        let _maintenance = self.maintenance();
        self.remove_object_unguarded(id)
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
    /// Looking at the timestamp and then deleting would leave a moment in
    /// between for the object to be stored again and deleted anyway. So the
    /// loose file is taken out of the way first and judged afterwards, and
    /// the packed copies are only buried once it has been judged stale: an
    /// object stored again at any point either shows a fresh file here or is
    /// written to a new one this never touches.
    pub(crate) fn remove_object_unless_written_since(
        &self,
        id: &ObjectId,
        cutoff: SystemTime,
    ) -> Result<Option<bool>> {
        let loose = self.take_loose(id, |written| written.is_some_and(|w| w <= cutoff))?;
        if loose == Taken::StoredAgain {
            return Ok(None);
        }
        let packed = self.tombstone_packed(id)?;
        Ok(Some(packed || loose == Taken::Removed))
    }

    /// Delete an object's loose file if `stale` says so of its timestamp.
    ///
    /// The file is moved aside before its timestamp is read. A writer storing
    /// the object again touches the file and then looks for it by name, so
    /// one of the two always notices the other: either the touch shows here
    /// and the file goes back, or the writer finds the name gone and writes
    /// the object afresh.
    pub(crate) fn take_loose(
        &self,
        id: &ObjectId,
        stale: impl Fn(Option<SystemTime>) -> bool,
    ) -> Result<Taken> {
        let path = self.loose_path(id);
        let aside =
            self.root
                .join("tmp")
                .join(format!("taken-{}.{}", id.to_hex(), writer_suffix()));
        match fs::rename(&path, &aside) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Taken::Gone),
            Err(e) => return Err(io_err("set an object aside")(e)),
        }
        let written = fs::metadata(&aside)
            .and_then(|metadata| metadata.modified())
            .ok();
        if stale(written) {
            fs::remove_file(&aside).map_err(io_err("remove object"))?;
            return Ok(Taken::Removed);
        }
        if let Err(e) = fs::rename(&aside, &path) {
            // Refused because the writer has already put a new file there,
            // which is as good. Anything else is worth hearing about.
            let replaced = path.exists();
            let _ = fs::remove_file(&aside);
            if !replaced {
                return Err(io_err("put a stored-again object back")(e));
            }
        }
        Ok(Taken::StoredAgain)
    }

    /// [`FsObjectStore::remove_object`] for a caller that already holds
    /// [`FsObjectStore::maintenance`].
    pub(crate) fn remove_object_unguarded(&self, id: &ObjectId) -> Result<bool> {
        let packed = self.tombstone_packed(id)?;
        let path = self.loose_path(id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(packed),
            Err(e) => Err(io_err("remove object")(e)),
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
        let path = self.loose_path(&id);
        // Idempotent: the same object is the same file, so a second write has
        // no bytes to store. It does have something to say: whoever stores an
        // object is about to reference it, and collection tells a transaction
        // in flight from garbage by how recently its objects were written. So
        // the file's timestamp is brought forward — best effort, because an
        // object that could not be touched is still stored.
        //
        // The file is looked for again after it is touched, and that order is
        // what makes this safe against a repack or a collection, which move
        // a loose file aside before they read its timestamp one last time:
        // either they see this touch and put the file back, or this sees the
        // file gone and writes it again.
        match touch(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ if path.exists() => return Ok(id),
            _ => {}
        }
        // Only the loose file is consulted. An object that is already in a
        // pack is written loose again all the same: the copy costs one small
        // file until the next repack, and it is what carries the fresh
        // timestamp — a pack's is shared by everything in it.
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(io_err("create object shard"))?;
        }

        let tmp = self
            .root
            .join("tmp")
            .join(format!("{}.{}", id.to_hex(), writer_suffix()));
        {
            let mut f = fs::File::create(&tmp).map_err(io_err("create temporary object"))?;
            f.write_all(LOOSE_MAGIC).map_err(io_err("write object"))?;
            f.write_all(&STORE_FORMAT_V1.to_le_bytes())
                .map_err(io_err("write object"))?;
            f.write_all(&kind.tag().to_le_bytes())
                .map_err(io_err("write object"))?;
            f.write_all(bytes).map_err(io_err("write object"))?;
            if self.durability == Durability::PerObject {
                f.sync_all().map_err(io_err("sync object"))?;
            }
        }
        match fs::rename(&tmp, &path) {
            Ok(()) => {
                if self.durability == Durability::OnFlush {
                    self.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(path);
                }
                Ok(id)
            }
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                // A concurrent writer that got there first stored the same
                // bytes, by definition — the name is the hash.
                if path.exists() {
                    Ok(id)
                } else {
                    Err(io_err("publish object")(e))
                }
            }
        }
    }

    fn has_object(&self, id: &ObjectId) -> Result<bool> {
        if self.loose_path(id).exists() {
            return Ok(true);
        }
        self.has_packed(id)
    }

    fn get_object(&self, id: &ObjectId) -> Result<StoredObject> {
        let Some((kind, bytes)) = self.read_loose(id)? else {
            return match self.read_packed(id)? {
                Some(object) => Ok(object),
                None => Err(ObjectError::NotFound(id.to_hex())),
            };
        };
        let actual = ObjectId::compute(kind, &bytes);
        if actual != *id {
            return Err(ObjectError::IdMismatch {
                expected: id.to_hex(),
                actual: actual.to_hex(),
            });
        }
        Ok(StoredObject {
            id: *id,
            kind,
            bytes,
        })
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
        let path = self.loose_path(id);
        let mut file = match fs::File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return self.lookup_packed(id),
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

pub(crate) fn io_err(what: &'static str) -> impl Fn(std::io::Error) -> ObjectError {
    move |source| ObjectError::Io { what, source }
}

/// Bring a file's modification time forward to now.
pub(crate) fn touch(path: &Path) -> std::io::Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

/// Make the names in a directory durable, where the platform can. Windows
/// will not open a directory this way, and there the error is the answer.
pub(crate) fn sync_directory(directory: &Path) {
    if let Ok(handle) = fs::File::open(directory) {
        let _ = handle.sync_all();
    }
}

/// Read the layout version out of an `info` file.
///
/// An empty or cut-short file is version 1: that is what a crash between
/// creating the file and writing its one line leaves behind, and only the
/// first version was ever written that way — a later one is renamed into
/// place whole. A version this build does not know is refused rather than
/// guessed at — reading a newer layout as an older one is how objects that are
/// there get reported missing.
fn parse_info(raw: &[u8]) -> Result<u16> {
    let unreadable = || ObjectError::Corrupt("the store's info file is unreadable".to_string());
    let text = std::str::from_utf8(raw).map_err(|_| unreadable())?.trim();
    if format!("{INFO_PREFIX} {STORE_FORMAT_V1}").starts_with(text) {
        return Ok(STORE_FORMAT_V1);
    }
    let version: u16 = text
        .strip_prefix(INFO_PREFIX)
        .and_then(|rest| rest.trim().parse().ok())
        .ok_or_else(unreadable)?;
    match version {
        STORE_FORMAT_V1 | STORE_FORMAT_V2 => Ok(version),
        0 => Err(unreadable()),
        newer => Err(ObjectError::UnsupportedFormat(newer)),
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
