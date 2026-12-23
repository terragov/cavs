//! Packs: everything a store did loose, it has to do packed — and nothing a
//! repack, a compaction or a crash in the middle of either does may cost an
//! object that was still wanted.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cavs_object::{
    collect, create_bundle, import_bundle, walk_reachable, BundleLimits, BundleOptions,
    CompactOptions, Durability, FsObjectStore, GcOptions, GraphSource, ObjectEnvelope, ObjectError,
    ObjectId, ObjectKind, ObjectStore, RepackOptions, RepackSkip, UnpackOptions, WalkOptions,
    STORE_FORMAT_V1, STORE_FORMAT_V2,
};

/// A store that does not sync its objects, so a test that stores a thousand
/// of them does not wait on the disk a thousand times. A repack still syncs
/// the packs it writes.
fn open(root: &Path) -> FsObjectStore {
    FsObjectStore::open(root)
        .unwrap()
        .with_durability(Durability::Never)
}

fn scratch() -> (tempfile::TempDir, FsObjectStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    (dir, store)
}

fn loose_path(store: &FsObjectStore, id: &ObjectId) -> PathBuf {
    let hex = id.to_hex();
    store.root().join("loose").join(&hex[..2]).join(&hex[2..])
}

fn loose_files(store: &FsObjectStore) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in fs::read_dir(store.root().join("loose")).unwrap() {
        for entry in fs::read_dir(shard.unwrap().path()).unwrap() {
            out.push(entry.unwrap().path());
        }
    }
    out
}

fn pack_files(store: &FsObjectStore, extension: &str) -> Vec<PathBuf> {
    let Ok(listing) = fs::read_dir(store.root().join("packs")) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = listing
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == extension))
        .collect();
    out.sort();
    out
}

/// Make a file look as if it was last written `age` ago.
fn backdate(path: &Path, age: Duration) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

/// Make everything in a store look `age` old: loose objects and packs.
fn backdate_store(store: &FsObjectStore, age: Duration) {
    for path in loose_files(store) {
        backdate(&path, age);
    }
    for path in pack_files(store, "pack") {
        backdate(&path, age);
    }
}

fn no_grace() -> GcOptions {
    GcOptions::default().with_grace(Duration::ZERO)
}

/// commit -> tree -> chunks. Returns the commit.
fn write_generation(store: &FsObjectStore, label: &str, chunks: usize) -> ObjectId {
    let chunk_ids: Vec<ObjectId> = (0..chunks)
        .map(|i| {
            store
                .put_object(ObjectKind::Chunk, format!("{label} chunk {i}").as_bytes())
                .unwrap()
        })
        .collect();
    let tree = store
        .put_envelope(
            &ObjectEnvelope::new(
                ObjectKind::Tree,
                chunk_ids,
                format!("{label} tree").into_bytes(),
            )
            .unwrap(),
        )
        .unwrap();
    store
        .put_envelope(
            &ObjectEnvelope::new(
                ObjectKind::Commit,
                vec![tree],
                format!("{label} commit").into_bytes(),
            )
            .unwrap(),
        )
        .unwrap()
}

/// A small generator, so a failing sequence can be run again from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Objects of every class a store holds, with real dependencies between the
/// structural ones, so that verification and the graph both have something
/// to decode.
fn assorted(count: usize) -> Vec<(ObjectKind, Vec<u8>)> {
    let mut out: Vec<(ObjectKind, Vec<u8>)> = Vec::with_capacity(count);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for i in 0..count {
        let body: Vec<u8> = (0..rng.below(900))
            .map(|j| (i as u8).wrapping_mul(31).wrapping_add(j as u8))
            .collect();
        let object = match i % 4 {
            0 => (
                ObjectKind::Chunk,
                [body, vec![i as u8, (i >> 8) as u8]].concat(),
            ),
            n => {
                let kind = [
                    ObjectKind::Tree,
                    ObjectKind::Commit,
                    ObjectKind::Application(7),
                ][n - 1];
                let mut dependencies: Vec<ObjectId> = out
                    .iter()
                    .rev()
                    .take(rng.below(4))
                    .map(|(kind, bytes)| ObjectId::compute(*kind, bytes))
                    .collect();
                dependencies.sort();
                let envelope =
                    ObjectEnvelope::new(kind, dependencies, [body, vec![i as u8]].concat())
                        .unwrap();
                (kind, envelope.canonical_bytes())
            }
        };
        out.push(object);
    }
    out
}

/// Everything a store can be asked about its objects, gathered so that two
/// states of a store can be compared path by path.
#[derive(Debug, PartialEq)]
struct Answers {
    listed: Vec<ObjectId>,
    count: u64,
    objects: Vec<(ObjectKind, Vec<u8>)>,
    verified: Vec<(ObjectKind, usize, usize)>,
    nodes: Vec<(ObjectKind, u64, Vec<ObjectId>)>,
    swept: (u64, u64),
}

fn answers(store: &FsObjectStore) -> Answers {
    let listed = store.list_objects().unwrap();
    let mut objects = Vec::new();
    let mut verified = Vec::new();
    let mut nodes = Vec::new();
    for id in &listed {
        assert!(store.has_object(id).unwrap(), "{id} is listed and absent");
        let object = store.get_object(id).unwrap();
        assert_eq!(object.id, *id);
        objects.push((object.kind, object.bytes));
        let check = store.verify_object(id).unwrap();
        verified.push((check.kind, check.stored_len, check.dependencies));
        let node = store.lookup(id).unwrap().unwrap();
        assert_eq!(node.id, *id);
        nodes.push((node.kind, node.stored_len, node.dependencies));
        assert!(store.object_written_at(id).unwrap().is_some());
    }
    let sweep = store.verify_all().unwrap();
    assert!(sweep.is_clean(), "{:?}", sweep.failures);
    Answers {
        count: store.object_count().unwrap(),
        listed,
        objects,
        verified,
        nodes,
        swept: (sweep.checked, sweep.bytes),
    }
}

/// Every read path gives the same answer for a packed object as it gave for
/// the loose one. Run with the store's default durability, so the syncs a
/// real repack makes are exercised too.
#[test]
fn every_read_path_answers_the_same_after_a_repack() {
    let dir = tempfile::tempdir().unwrap();
    let store = FsObjectStore::open(dir.path().join("objects")).unwrap();
    let started = SystemTime::now() - Duration::from_secs(5);
    for (kind, bytes) in assorted(120) {
        store.put_object(kind, &bytes).unwrap();
    }
    let loose = answers(&store);
    assert_eq!(loose.count, 120);
    assert_eq!(store.pack_stats().unwrap().loose_objects, 120);

    let report = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(report.objects_packed, 120);
    assert_eq!(report.loose_removed, 120);
    assert_eq!(report.packs_written, 1);
    assert!(report.skipped.is_empty());
    assert_eq!(
        report.bytes_packed,
        loose
            .objects
            .iter()
            .map(|(_, b)| b.len() as u64)
            .sum::<u64>()
    );
    assert!(loose_files(&store).is_empty());
    assert_eq!(pack_files(&store, "pack").len(), 1);
    assert_eq!(pack_files(&store, "idx").len(), 1);
    assert_eq!(
        fs::read_dir(store.root().join("tmp")).unwrap().count(),
        0,
        "a repack left a temporary file"
    );

    let stats = store.pack_stats().unwrap();
    assert_eq!(
        (stats.packs, stats.packed_objects, stats.loose_objects),
        (1, 120, 0)
    );
    assert_eq!(
        stats.pack_bytes,
        fs::metadata(&pack_files(&store, "pack")[0]).unwrap().len()
    );
    assert_eq!((stats.tombstoned_objects, stats.tombstoned_bytes), (0, 0));

    assert_eq!(answers(&store), loose);
    // A packed object is as old as it was, not as old as the epoch and not
    // newer than now.
    for id in &loose.listed {
        let written = store.object_written_at(id).unwrap().unwrap();
        assert!(written >= started && written <= SystemTime::now());
    }
    // Absent is still absent.
    let ghost = ObjectId::from_blake3([0xa5; 32]);
    assert!(!store.has_object(&ghost).unwrap());
    assert!(matches!(
        store.get_object(&ghost),
        Err(ObjectError::NotFound(_))
    ));
    assert!(store.lookup(&ghost).unwrap().is_none());
    assert_eq!(store.object_written_at(&ghost).unwrap(), None);

    drop(store);
    assert_eq!(answers(&open(&dir.path().join("objects"))), loose);
}

/// A second repack has nothing to do, and packing is idempotent down to the
/// file name: the same objects are the same pack.
#[test]
fn repacking_twice_is_repacking_once() {
    let (_dir, store) = scratch();
    let (_other_dir, other) = scratch();
    let mut objects = assorted(40);
    for (kind, bytes) in &objects {
        store.put_object(*kind, bytes).unwrap();
    }
    objects.reverse();
    for (kind, bytes) in &objects {
        other.put_object(*kind, bytes).unwrap();
    }
    store.repack(&RepackOptions::default()).unwrap();
    other.repack(&RepackOptions::default()).unwrap();
    let name = |store: &FsObjectStore| {
        pack_files(store, "pack")[0]
            .file_name()
            .map(|n| n.to_owned())
    };
    assert_eq!(name(&store), name(&other));
    assert_eq!(
        fs::read(&pack_files(&store, "pack")[0]).unwrap(),
        fs::read(&pack_files(&other, "pack")[0]).unwrap()
    );

    let again = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(again.objects_packed, 0);
    assert_eq!(again.packs_written, 0);
    assert_eq!(pack_files(&store, "pack").len(), 1);
}

#[test]
fn a_dry_run_repack_changes_nothing_and_says_the_same_thing() {
    let (_dir, store) = scratch();
    for (kind, bytes) in assorted(30) {
        store.put_object(kind, &bytes).unwrap();
    }
    let planned = store.repack(&RepackOptions::dry_run()).unwrap();
    assert!(planned.dry_run);
    assert_eq!(loose_files(&store).len(), 30);
    assert!(pack_files(&store, "pack").is_empty());
    assert_eq!(store.format(), STORE_FORMAT_V1);

    let done = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(
        (
            planned.objects_packed,
            planned.bytes_packed,
            planned.packs_written
        ),
        (done.objects_packed, done.bytes_packed, done.packs_written)
    );
    assert_eq!(planned.loose_removed, done.loose_removed);
}

/// Storing an object that is already loose must still leave a mark: the
/// collector tells a transaction in flight from garbage by this timestamp.
#[test]
fn storing_a_loose_object_again_brings_its_timestamp_forward() {
    let (_dir, store) = scratch();
    let id = store
        .put_object(ObjectKind::Tree, b"old and loose")
        .unwrap();
    backdate(&loose_path(&store, &id), Duration::from_secs(3 * 3600));
    let old = store.object_written_at(&id).unwrap().unwrap();
    assert!(old < SystemTime::now() - Duration::from_secs(2 * 3600));

    let before = SystemTime::now() - Duration::from_secs(5);
    assert_eq!(
        store
            .put_object(ObjectKind::Tree, b"old and loose")
            .unwrap(),
        id
    );
    assert!(store.object_written_at(&id).unwrap().unwrap() >= before);
    assert_eq!(store.object_count().unwrap(), 1);
    assert_eq!(store.get_object(&id).unwrap().bytes, b"old and loose");

    // Which is exactly what keeps a collection off it.
    backdate(&loose_path(&store, &id), Duration::from_secs(3 * 3600));
    store
        .put_object(ObjectKind::Tree, b"old and loose")
        .unwrap();
    let report = collect(&store, &|| Ok(Vec::new()), &GcOptions::default()).unwrap();
    assert_eq!(report.kept_by_grace, 1);
    assert!(store.has_object(&id).unwrap());
}

/// An object that is only in a pack has no timestamp of its own, so storing
/// it again writes it loose again — and the next repack must not undo that
/// by deleting the loose copy in favour of the old pack.
#[test]
fn storing_a_packed_object_again_writes_it_loose_and_keeps_it_young() {
    let (_dir, store) = scratch();
    let ids: Vec<ObjectId> = (0..6u8)
        .map(|i| store.put_object(ObjectKind::Tree, &[i; 40]).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    backdate_store(&store, Duration::from_secs(3 * 3600));
    let long_ago = SystemTime::now() - Duration::from_secs(2 * 3600);
    assert!(store.object_written_at(&ids[0]).unwrap().unwrap() < long_ago);
    assert!(!loose_path(&store, &ids[0]).exists());

    assert_eq!(
        store.put_object(ObjectKind::Tree, &[0; 40]).unwrap(),
        ids[0]
    );
    assert!(
        loose_path(&store, &ids[0]).exists(),
        "no loose copy was written"
    );
    assert!(store.object_written_at(&ids[0]).unwrap().unwrap() > long_ago);
    assert!(store.object_written_at(&ids[1]).unwrap().unwrap() < long_ago);
    // In two places, counted once.
    assert_eq!(store.object_count().unwrap(), 6);
    assert_eq!(store.list_objects().unwrap().len(), 6);
    assert_eq!(store.get_object(&ids[0]).unwrap().bytes, vec![0u8; 40]);

    let report = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!((report.objects_packed, report.objects_repacked), (1, 1));
    assert_eq!((report.loose_removed, report.duplicates_removed), (1, 0));
    assert!(loose_files(&store).is_empty());
    // Still young, though it is packed again; the others still old.
    assert!(store.object_written_at(&ids[0]).unwrap().unwrap() > long_ago);
    assert!(store.object_written_at(&ids[1]).unwrap().unwrap() < long_ago);
    // And the copy in the old pack is dead weight a compaction can see.
    let stats = store.pack_stats().unwrap();
    assert_eq!(
        (stats.packs, stats.packed_objects, stats.tombstoned_objects),
        (2, 6, 1)
    );
    assert_eq!(store.object_count().unwrap(), 6);

    // A collection with a grace period keeps the one that was stored again
    // and takes the rest.
    let report = collect(
        &store,
        &|| Ok(Vec::new()),
        &GcOptions::default().with_grace(Duration::from_secs(3600)),
    )
    .unwrap();
    assert_eq!(report.removed_count(), 5);
    assert_eq!(store.list_objects().unwrap(), vec![ids[0]]);
}

/// A loose copy no younger than the pack that holds the object is what a
/// repack interrupted before its deletions leaves. It is simply deleted.
#[test]
fn a_loose_copy_the_pack_already_answers_for_is_only_deleted() {
    let (_dir, store) = scratch();
    let objects = assorted(20);
    let copy_of: BTreeMap<PathBuf, Vec<u8>> = objects
        .iter()
        .map(|(kind, bytes)| {
            let id = store.put_object(*kind, bytes).unwrap();
            let path = loose_path(&store, &id);
            (path.clone(), fs::read(path).unwrap())
        })
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    let pack = fs::metadata(&pack_files(&store, "pack")[0]).unwrap();
    // Put the loose files back exactly as they were, as if the repack had
    // stopped right after publishing.
    for (path, raw) in &copy_of {
        fs::write(path, raw).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(pack.modified().unwrap() - Duration::from_secs(1))
            .unwrap();
    }
    assert_eq!(store.object_count().unwrap(), 20);

    let report = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!((report.objects_packed, report.packs_written), (0, 0));
    assert_eq!((report.loose_removed, report.duplicates_removed), (20, 20));
    assert!(loose_files(&store).is_empty());
    assert_eq!(pack_files(&store, "pack").len(), 1);
    assert_eq!(store.pack_stats().unwrap().tombstoned_objects, 0);
    assert_eq!(answers(&store).count, 20);
}

/// A loose object that does not hash to its name is never given a pack's
/// fresh checksum. It stays where it is, and is reported.
#[test]
fn a_damaged_loose_object_is_reported_and_not_packed() {
    let (_dir, store) = scratch();
    let good = store.put_object(ObjectKind::Chunk, b"sound").unwrap();
    let bad = store
        .put_object(ObjectKind::Chunk, b"about to rot")
        .unwrap();
    let cut = store
        .put_object(ObjectKind::Chunk, b"about to be cut short")
        .unwrap();
    let path = loose_path(&store, &bad);
    let mut raw = fs::read(&path).unwrap();
    let last = raw.len() - 1;
    raw[last] ^= 0xff;
    fs::write(&path, &raw).unwrap();
    fs::write(loose_path(&store, &cut), b"CAVS").unwrap();

    let report = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(report.objects_packed, 1);
    assert_eq!(report.loose_removed, 1);
    let skipped: BTreeSet<ObjectId> = report.skipped.iter().map(|(id, _)| *id).collect();
    assert_eq!(skipped, BTreeSet::from([bad, cut]));
    assert!(report
        .skipped
        .iter()
        .all(|(_, why)| matches!(why, RepackSkip::Damaged(_))));
    assert!(loose_path(&store, &bad).exists());
    assert!(loose_path(&store, &cut).exists());
    assert_eq!(store.get_object(&good).unwrap().bytes, b"sound");
    assert!(store.get_object(&bad).is_err());
    assert_eq!(store.verify_all().unwrap().failures.len(), 2);
}

#[test]
fn a_removed_packed_object_is_gone_from_every_read_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let objects = assorted(40);
    let ids: Vec<ObjectId> = objects
        .iter()
        .map(|(kind, bytes)| store.put_object(*kind, bytes).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    // One of them in both places at once.
    store.put_object(objects[3].0, &objects[3].1).unwrap();

    let removed: Vec<ObjectId> = ids.iter().copied().step_by(3).collect();
    for id in &removed {
        assert!(store.remove_object(id).unwrap());
        assert!(!store.remove_object(id).unwrap(), "removed twice");
    }
    assert!(!store
        .remove_object(&ObjectId::from_blake3([1; 32]))
        .unwrap());

    let check = |store: &FsObjectStore| {
        let listed = store.list_objects().unwrap();
        for id in &ids {
            let gone = removed.contains(id);
            assert_eq!(store.has_object(id).unwrap(), !gone);
            assert_eq!(listed.contains(id), !gone);
            assert_eq!(store.lookup(id).unwrap().is_some(), !gone);
            assert_eq!(store.object_written_at(id).unwrap().is_some(), !gone);
            if gone {
                assert!(matches!(
                    store.get_object(id),
                    Err(ObjectError::NotFound(_))
                ));
                assert!(store.verify_object(id).is_err());
            } else {
                assert!(store.verify_object(id).is_ok());
            }
        }
        assert_eq!(
            store.object_count().unwrap(),
            (ids.len() - removed.len()) as u64
        );
        let sweep = store.verify_all().unwrap();
        assert!(sweep.is_clean());
        assert_eq!(sweep.checked, (ids.len() - removed.len()) as u64);
        let stats = store.pack_stats().unwrap();
        assert_eq!(stats.tombstoned_objects, removed.len() as u64);
        assert_eq!(stats.packed_objects, (ids.len() - removed.len()) as u64);
    };
    check(&store);
    store.flush().unwrap();
    drop(store);
    check(&open(&root));

    // Removed is not forbidden: storing one again brings it back.
    let store = open(&root);
    assert_eq!(
        store.put_object(objects[0].0, &objects[0].1).unwrap(),
        ids[0]
    );
    assert_eq!(store.get_object(&ids[0]).unwrap().bytes, objects[0].1);
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(store.get_object(&ids[0]).unwrap().bytes, objects[0].1);
    assert_eq!(open(&root).get_object(&ids[0]).unwrap().bytes, objects[0].1);
}

/// With the store's default durability a removal from a pack is made
/// durable by `flush`, like everything else, and by a per-object store at
/// once. Either way the tombstone file holds it.
#[test]
fn a_removal_from_a_pack_follows_the_stores_durability() {
    for durability in [
        Durability::OnFlush,
        Durability::PerObject,
        Durability::Never,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = FsObjectStore::open(dir.path().join("objects"))
            .unwrap()
            .with_durability(durability);
        let keep = store.put_object(ObjectKind::Tree, b"keep").unwrap();
        let drop_me = store.put_object(ObjectKind::Tree, b"drop").unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        assert!(store.remove_object(&drop_me).unwrap());
        store.flush().unwrap();
        assert_eq!(pack_files(&store, "del").len(), 1);
        let reopened = FsObjectStore::open(dir.path().join("objects")).unwrap();
        assert!(!reopened.has_object(&drop_me).unwrap());
        assert!(reopened.has_object(&keep).unwrap());
    }
}

#[test]
fn compaction_drops_what_was_removed_and_keeps_the_rest_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let objects = assorted(90);
    let ids: Vec<ObjectId> = objects
        .iter()
        .map(|(kind, bytes)| store.put_object(*kind, bytes).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    let size_before = fs::metadata(&pack_files(&store, "pack")[0]).unwrap().len();

    for id in ids.iter().step_by(2) {
        assert!(store.remove_object(id).unwrap());
    }
    let stats = store.pack_stats().unwrap();
    assert_eq!(stats.tombstoned_objects, 45);
    assert!(stats.tombstoned_bytes > 0);
    assert_eq!(stats.pack_bytes, size_before, "a removal rewrote the pack");

    let planned = store.compact_packs(&CompactOptions::dry_run()).unwrap();
    assert!(planned.dry_run);
    assert_eq!(
        fs::metadata(&pack_files(&store, "pack")[0]).unwrap().len(),
        size_before
    );
    assert_eq!(pack_files(&store, "del").len(), 1);

    let report = store.compact_packs(&CompactOptions::default()).unwrap();
    assert_eq!(report.objects_dropped, 45);
    assert_eq!(report.objects_kept, 45);
    assert_eq!((report.packs_rewritten, report.packs_written), (1, 1));
    assert_eq!(report.bytes_reclaimed, stats.tombstoned_bytes);
    assert!(report.damaged.is_empty());
    assert_eq!(
        (
            planned.objects_dropped,
            planned.objects_kept,
            planned.bytes_reclaimed
        ),
        (
            report.objects_dropped,
            report.objects_kept,
            report.bytes_reclaimed
        )
    );
    assert_eq!((planned.packs_rewritten, planned.packs_written), (1, 1));

    let packs = pack_files(&store, "pack");
    assert_eq!(packs.len(), 1);
    assert_eq!(
        fs::metadata(&packs[0]).unwrap().len(),
        size_before - report.bytes_reclaimed
    );
    assert!(pack_files(&store, "del").is_empty());
    assert_eq!(pack_files(&store, "idx").len(), 1);
    assert_eq!(fs::read_dir(store.root().join("tmp")).unwrap().count(), 0);

    for store in [&store, &open(&root)] {
        for (index, id) in ids.iter().enumerate() {
            if index % 2 == 0 {
                assert!(!store.has_object(id).unwrap());
                assert!(matches!(
                    store.get_object(id),
                    Err(ObjectError::NotFound(_))
                ));
            } else {
                let object = store.get_object(id).unwrap();
                assert_eq!(
                    (object.kind, &object.bytes),
                    (objects[index].0, &objects[index].1)
                );
            }
        }
        assert_eq!(store.object_count().unwrap(), 45);
        assert!(store.verify_all().unwrap().is_clean());
        let stats = store.pack_stats().unwrap();
        assert_eq!((stats.tombstoned_objects, stats.tombstoned_bytes), (0, 0));
    }

    // Nothing left to drop, nothing done.
    let idle = store.compact_packs(&CompactOptions::default()).unwrap();
    assert_eq!((idle.packs_rewritten, idle.packs_written), (0, 0));
}

#[test]
fn a_pack_is_left_alone_until_enough_of_it_is_dead() {
    let (_dir, store) = scratch();
    let ids: Vec<ObjectId> = (0..100u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[i; 100]).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    let before = pack_files(&store, "pack");
    for id in &ids[..10] {
        store.remove_object(id).unwrap();
    }
    let report = store.compact_packs(&CompactOptions::default()).unwrap();
    assert_eq!((report.packs_rewritten, report.objects_dropped), (0, 0));
    assert_eq!(pack_files(&store, "pack"), before);

    let report = store
        .compact_packs(&CompactOptions::default().with_min_dead_ratio(0.05))
        .unwrap();
    assert_eq!((report.packs_rewritten, report.objects_dropped), (1, 10));
    assert_ne!(pack_files(&store, "pack"), before);

    // A pack that is entirely dead is replaced by nothing at all.
    for id in &ids[10..] {
        store.remove_object(id).unwrap();
    }
    let report = store.compact_packs(&CompactOptions::default()).unwrap();
    assert_eq!((report.packs_rewritten, report.packs_written), (1, 0));
    assert!(pack_files(&store, "pack").is_empty());
    assert!(pack_files(&store, "idx").is_empty());
    assert_eq!(store.object_count().unwrap(), 0);
}

#[test]
fn small_packs_are_folded_together() {
    let (_dir, store) = scratch();
    let mut ids = Vec::new();
    for round in 0..5u8 {
        for i in 0..10u8 {
            ids.push(store.put_object(ObjectKind::Chunk, &[round, i, 9]).unwrap());
        }
        store.repack(&RepackOptions::default()).unwrap();
    }
    assert_eq!(pack_files(&store, "pack").len(), 5);
    // Not by default.
    store.compact_packs(&CompactOptions::default()).unwrap();
    assert_eq!(pack_files(&store, "pack").len(), 5);

    let report = store
        .compact_packs(&CompactOptions::default().folding_packs_under(1 << 20))
        .unwrap();
    assert_eq!((report.packs_rewritten, report.packs_written), (5, 1));
    assert_eq!((report.objects_kept, report.objects_dropped), (50, 0));
    assert_eq!(pack_files(&store, "pack").len(), 1);
    for id in &ids {
        assert!(store.get_object(id).is_ok());
    }
    // One small pack on its own is not rewritten into itself for ever.
    let before = pack_files(&store, "pack");
    let report = store
        .compact_packs(&CompactOptions::default().folding_packs_under(1 << 20))
        .unwrap();
    assert_eq!(report.packs_rewritten, 0);
    assert_eq!(pack_files(&store, "pack"), before);
}

/// Folding must not make old objects look new, or a store that is compacted
/// regularly would never be collected.
#[test]
fn compaction_does_not_make_old_objects_young() {
    let (_dir, store) = scratch();
    let old: Vec<ObjectId> = (0..10u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[1, i]).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    let older: Vec<ObjectId> = (0..10u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[2, i]).unwrap())
        .collect();
    backdate_store(&store, Duration::from_secs(5 * 3600));
    store.repack(&RepackOptions::default()).unwrap();
    for path in pack_files(&store, "pack") {
        backdate(&path, Duration::from_secs(4 * 3600));
    }
    assert!(store.remove_object(&old[0]).unwrap());

    let report = store
        .compact_packs(&CompactOptions::forced().folding_packs_under(1 << 20))
        .unwrap();
    assert_eq!(report.packs_written, 1);
    let cutoff = SystemTime::now() - Duration::from_secs(3 * 3600);
    for id in old[1..].iter().chain(&older) {
        assert!(store.object_written_at(id).unwrap().unwrap() < cutoff);
    }
    let report = collect(
        &store,
        &|| Ok(Vec::new()),
        &GcOptions::default().with_grace(Duration::from_secs(3600)),
    )
    .unwrap();
    assert_eq!(report.removed_count(), 19);
}

#[test]
fn only_objects_older_than_the_minimum_age_are_packed() {
    let (_dir, store) = scratch();
    let old: Vec<ObjectId> = (0..12u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[b'o', i]).unwrap())
        .collect();
    backdate_store(&store, Duration::from_secs(2 * 3600));
    let young: Vec<ObjectId> = (0..7u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[b'y', i]).unwrap())
        .collect();

    let options = RepackOptions::default().with_min_age(Duration::from_secs(3600));
    let report = store.repack(&options).unwrap();
    assert_eq!((report.objects_packed, report.too_young), (12, 7));
    assert_eq!(report.loose_removed, 12);
    for id in &old {
        assert!(!loose_path(&store, id).exists());
        assert!(store.get_object(id).is_ok());
    }
    for id in &young {
        assert!(loose_path(&store, id).exists());
        assert!(store.get_object(id).is_ok());
    }
    // A pack of old objects is an old pack: nothing in it looks newly
    // stored merely for having been moved.
    let cutoff = SystemTime::now() - Duration::from_secs(3600);
    assert!(store.object_written_at(&old[0]).unwrap().unwrap() < cutoff);
    assert_eq!(store.object_count().unwrap(), 19);
}

#[test]
fn a_full_pack_is_closed_and_another_started() {
    let (_dir, store) = scratch();
    let ids: Vec<ObjectId> = (0..100u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[i; 1024]).unwrap())
        .collect();
    let limit = 16 * 1024;
    let report = store
        .repack(&RepackOptions::default().with_max_pack_bytes(limit))
        .unwrap();
    assert_eq!(report.objects_packed, 100);
    assert!(report.packs_written >= 6, "{} packs", report.packs_written);
    let packs = pack_files(&store, "pack");
    assert_eq!(packs.len() as u64, report.packs_written);
    for pack in &packs {
        // Closed as soon as it reached the limit, so over by one object at
        // most.
        assert!(fs::metadata(pack).unwrap().len() < limit + 1024 + 64);
    }
    let stats = store.pack_stats().unwrap();
    assert_eq!(
        (stats.packs, stats.packed_objects),
        (report.packs_written, 100)
    );
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(store.get_object(id).unwrap().bytes, vec![i as u8; 1024]);
    }
    assert_eq!(store.list_objects().unwrap().len(), 100);

    // An object larger than the limit still gets packed, in a pack of its
    // own.
    let big = store.put_object(ObjectKind::Chunk, &[7; 100_000]).unwrap();
    let report = store
        .repack(&RepackOptions::default().with_max_pack_bytes(limit))
        .unwrap();
    assert_eq!((report.objects_packed, report.packs_written), (1, 1));
    assert_eq!(store.get_object(&big).unwrap().bytes.len(), 100_000);

    // And compaction honours the same limit.
    let report = store
        .compact_packs(&CompactOptions::forced().with_max_pack_bytes(64 * 1024))
        .unwrap();
    assert_eq!(report.objects_kept, 101);
    assert!(report.packs_written >= 2);
    assert_eq!(
        pack_files(&store, "pack").len() as u64,
        report.packs_written
    );
    for id in ids.iter().chain([&big]) {
        assert!(store.get_object(id).is_ok());
    }
}

/// A handle opened before another handle repacked and compacted has a view
/// of the packs that is out of date. A miss makes it look again.
#[test]
fn a_second_handle_keeps_reading_through_repacks_and_compactions_it_did_not_make() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let first = open(&root);
    let objects = assorted(60);
    let ids: Vec<ObjectId> = objects
        .iter()
        .map(|(kind, bytes)| first.put_object(*kind, bytes).unwrap())
        .collect();
    let read_all = |store: &FsObjectStore, skip: &[ObjectId]| {
        for (index, id) in ids.iter().enumerate() {
            if skip.contains(id) {
                continue;
            }
            assert!(store.has_object(id).unwrap(), "{id} went missing");
            assert_eq!(store.get_object(id).unwrap().bytes, objects[index].1);
            assert!(store.lookup(id).unwrap().is_some());
        }
    };

    // Opened while everything is loose, and used, so its view is settled:
    // no packs.
    let second = open(&root);
    read_all(&second, &[]);
    assert!(!second.has_object(&ObjectId::from_blake3([2; 32])).unwrap());

    first.repack(&RepackOptions::default()).unwrap();
    assert!(loose_files(&first).is_empty());
    read_all(&second, &[]);
    assert_eq!(
        second.list_objects().unwrap(),
        first.list_objects().unwrap()
    );

    // Now its view holds a pack that is about to be replaced.
    let removed: Vec<ObjectId> = ids.iter().copied().step_by(2).collect();
    for id in &removed {
        first.remove_object(id).unwrap();
    }
    first.compact_packs(&CompactOptions::default()).unwrap();
    read_all(&second, &removed);
    assert_eq!(
        second.list_objects().unwrap(),
        first.list_objects().unwrap()
    );
    for id in &removed {
        assert!(!second.has_object(id).unwrap());
    }

    // And objects that only ever existed in a pack it has not seen.
    let late: Vec<ObjectId> = (0..20u8)
        .map(|i| first.put_object(ObjectKind::Chunk, &[b'l', i]).unwrap())
        .collect();
    first.repack(&RepackOptions::default()).unwrap();
    first
        .compact_packs(&CompactOptions::forced().folding_packs_under(1 << 20))
        .unwrap();
    for id in &late {
        assert!(second.get_object(id).is_ok());
    }
    read_all(&second, &removed);
    assert_eq!(second.pack_stats().unwrap(), first.pack_stats().unwrap());
    assert!(second.verify_all().unwrap().is_clean());

    // The other direction: the second handle repacks, the first reads.
    let later = second
        .put_object(ObjectKind::Chunk, b"through the second")
        .unwrap();
    second.repack(&RepackOptions::default()).unwrap();
    assert_eq!(
        first.get_object(&later).unwrap().bytes,
        b"through the second"
    );
}

/// The test the design exists for: readers in the middle of everything
/// maintenance can do to a store, and not one read that fails.
#[test]
fn readers_never_miss_while_a_store_is_repacked_collected_and_compacted() {
    let (_dir, store) = scratch();
    let roots: Vec<ObjectId> = (0..24)
        .map(|i| write_generation(&store, &format!("live {i}"), 40))
        .collect();
    let live: Vec<(ObjectId, Vec<u8>)> = store
        .list_objects()
        .unwrap()
        .into_iter()
        .map(|id| (id, store.get_object(&id).unwrap().bytes))
        .collect();
    assert_eq!(live.len(), 24 * 42);

    let done = AtomicBool::new(false);
    let failed = AtomicUsize::new(0);
    let reads = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for reader in 0..6u64 {
            let (store, live, done, failed, reads) = (&store, &live, &done, &failed, &reads);
            scope.spawn(move || {
                let mut rng = Rng(0x1234_5678 + reader);
                while !done.load(Ordering::Acquire) {
                    let (id, bytes) = &live[rng.below(live.len())];
                    let sound = match rng.below(4) {
                        0 => store.has_object(id).is_ok_and(|has| has),
                        1 => store.lookup(id).is_ok_and(|node| node.is_some()),
                        _ => store
                            .get_object(id)
                            .is_ok_and(|object| &object.bytes == bytes),
                    };
                    if !sound {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }

        let small = RepackOptions::default().with_max_pack_bytes(48 * 1024);
        store.repack(&small).unwrap();
        for round in 0..6 {
            // Garbage arrives, is packed, and is collected out of the packs.
            write_generation(&store, &format!("garbage {round}"), 200);
            store.repack(&small).unwrap();
            let report = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
            assert_eq!(report.removed_count(), 202);
            store.compact_packs(&CompactOptions::default()).unwrap();
            // Live objects are stored again, which writes them loose again
            // and packs them a second time.
            for (id, bytes) in live.iter().skip(round).step_by(7) {
                let kind = store.get_object(id).unwrap().kind;
                assert_eq!(store.put_object(kind, bytes).unwrap(), *id);
            }
            store.repack(&small).unwrap();
            store
                .compact_packs(
                    &CompactOptions::forced()
                        .folding_packs_under(1 << 20)
                        .with_max_pack_bytes(64 * 1024),
                )
                .unwrap();
        }
        // Let the readers run against the final state for a moment too.
        let target = reads.load(Ordering::Relaxed) + 2_000;
        while reads.load(Ordering::Relaxed) < target {
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);
    });

    assert_eq!(failed.load(Ordering::Relaxed), 0, "a read failed");
    assert!(reads.load(Ordering::Relaxed) > 0);
    assert_eq!(
        store.list_objects().unwrap(),
        live.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    );
    assert!(store.verify_all().unwrap().is_clean());
    assert!(loose_files(&store).is_empty());
    assert_eq!(store.pack_stats().unwrap().tombstoned_objects, 0);
}

/// An object that has just been stored is in use, whatever the store was
/// doing to it at that moment: being packed, having its loose copy deleted,
/// or being collected as garbage because the copy the collector looked at
/// was old.
#[test]
fn an_object_just_stored_survives_a_repack_and_a_collection_running_at_once() {
    let (_dir, store) = scratch();
    let objects: Vec<(ObjectId, Vec<u8>)> = (0..1000u32)
        .map(|i| {
            let bytes = format!("stored again and again {i}").into_bytes();
            (store.put_object(ObjectKind::Chunk, &bytes).unwrap(), bytes)
        })
        .collect();
    let grace = GcOptions::default().with_grace(Duration::from_secs(1800));
    let lost = AtomicUsize::new(0);
    let mut collected = 0;

    for round in 0..6u64 {
        // Nothing refers to any of them and all of them look old, packed or
        // loose: a collection takes whatever is not stored again in time.
        if round % 2 == 0 {
            store.repack(&RepackOptions::default()).unwrap();
        }
        backdate_store(&store, Duration::from_secs(6 * 3600));

        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for writer in 0..3u64 {
                let (store, objects, done, lost) = (&store, &objects, &done, &lost);
                scope.spawn(move || {
                    let mut rng = Rng(0xfeed + writer * 31 + round);
                    while !done.load(Ordering::Acquire) {
                        let (id, bytes) = &objects[rng.below(objects.len())];
                        assert_eq!(store.put_object(ObjectKind::Chunk, bytes).unwrap(), *id);
                        if !store
                            .get_object(id)
                            .is_ok_and(|object| &object.bytes == bytes)
                        {
                            lost.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
            scope.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    store.repack(&RepackOptions::default()).unwrap();
                    store.compact_packs(&CompactOptions::default()).unwrap();
                    // Maintenance takes turns, and a loop that asks again
                    // the moment it is done would never give one up.
                    std::thread::sleep(Duration::from_millis(2));
                }
            });
            for _ in 0..2 {
                collected += collect(&store, &|| Ok(Vec::new()), &grace)
                    .unwrap()
                    .removed_count();
            }
            done.store(true, Ordering::Release);
        });

        // Whatever the collection took, storing puts back; what it left is
        // sound.
        for (id, bytes) in &objects {
            store.put_object(ObjectKind::Chunk, bytes).unwrap();
            assert_eq!(&store.get_object(id).unwrap().bytes, bytes);
        }
        assert_eq!(store.object_count().unwrap(), objects.len() as u64);
    }

    assert_eq!(
        lost.load(Ordering::Relaxed),
        0,
        "a stored object was collected"
    );
    assert!(collected > 0, "the collections never had anything to take");
    let report = collect(&store, &|| Ok(Vec::new()), &grace).unwrap();
    assert!(report.removed.is_empty());
    assert!(store.verify_all().unwrap().is_clean());
}

/// A repack that died while writing leaves files in `tmp/`. They are not
/// objects, not packs, and are cleared once they are old.
#[test]
fn a_temporary_pack_left_by_a_crash_is_ignored_and_later_removed() {
    let (_dir, store) = scratch();
    let ids: Vec<ObjectId> = (0..10u8)
        .map(|i| store.put_object(ObjectKind::Chunk, &[i]).unwrap())
        .collect();
    let stray = [
        store.root().join("tmp").join("pack-4242.7.pack"),
        store.root().join("tmp").join("pack-4242.7.idx"),
    ];
    fs::write(&stray[0], b"CAVSPCK\x01\x01\x00 half a pack").unwrap();
    fs::write(&stray[1], b"CAVSPIX\x01").unwrap();

    assert_eq!(store.object_count().unwrap(), 10);
    assert!(store.verify_all().unwrap().is_clean());

    // Young enough that something might still be writing them.
    let report = store.repack(&RepackOptions::default()).unwrap();
    assert_eq!((report.objects_packed, report.leftovers_removed), (10, 0));
    assert!(stray.iter().all(|path| path.exists()));

    let report = store
        .compact_packs(&CompactOptions::default().with_leftover_grace(Duration::ZERO))
        .unwrap();
    assert_eq!(report.leftovers_removed, 2);
    assert!(stray.iter().all(|path| !path.exists()));
    for id in &ids {
        assert!(store.get_object(id).is_ok());
    }
}

/// Build the pack a store's loose objects would go into, without touching
/// the store: the same objects packed in a scratch store.
fn pack_elsewhere(objects: &[(ObjectKind, Vec<u8>)]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let (dir, scratch) = scratch();
    for (kind, bytes) in objects {
        scratch.put_object(*kind, bytes).unwrap();
    }
    scratch.repack(&RepackOptions::default()).unwrap();
    let pack = pack_files(&scratch, "pack").remove(0);
    let index = pack_files(&scratch, "idx").remove(0);
    (dir, pack, index)
}

/// A crash between the two renames: the pack has its name and the index
/// does not exist. The pack is read all the same, the loose objects are all
/// still there, and the next repack gives the pack its index and finishes
/// the job.
#[test]
fn a_pack_without_an_index_is_read_and_given_one() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let objects = assorted(30);
    {
        let store = open(&root);
        for (kind, bytes) in &objects {
            store.put_object(*kind, bytes).unwrap();
        }
    }
    let (_elsewhere, pack, index) = pack_elsewhere(&objects);
    fs::create_dir_all(root.join("packs")).unwrap();
    let stranded = root.join("packs").join(pack.file_name().unwrap());
    fs::copy(&pack, &stranded).unwrap();

    let store = open(&root);
    let stats = store.pack_stats().unwrap();
    assert_eq!((stats.packs, stats.packed_objects), (1, 30));
    assert!(stats.ignored_packs.is_empty());
    assert_eq!(stats.packs_without_index.len(), 1);
    assert!(stats.packs_without_index[0].1.contains("missing"));
    assert!(pack_files(&store, "idx").is_empty(), "a read wrote a file");
    let before = answers(&store);
    assert_eq!(before.count, 30);
    assert_eq!(loose_files(&store).len(), 30);

    // However old the pack is, it is never a leftover.
    backdate(&stranded, Duration::from_secs(24 * 3600));
    let report = store
        .repack(&RepackOptions::default().with_leftover_grace(Duration::ZERO))
        .unwrap();
    assert_eq!((report.indexes_rebuilt, report.leftovers_removed), (1, 0));
    assert_eq!(report.loose_removed, 30);
    assert_eq!(
        fs::read(&pack_files(&store, "idx")[0]).unwrap(),
        fs::read(&index).unwrap(),
        "not the index the pack was written with"
    );
    assert!(loose_files(&store).is_empty());
    assert_eq!(answers(&store), before);
    let reopened = open(&root);
    assert!(reopened
        .pack_stats()
        .unwrap()
        .packs_without_index
        .is_empty());
    assert_eq!(answers(&reopened), before);
}

/// An index that fails its checksum, is cut short, was built for another
/// pack or is not there at all is not believed — and is not needed: the pack
/// says everything the index said. Every object is still read, a collection
/// still sees what is reachable, and the next repack writes the index again.
#[test]
fn a_damaged_index_is_not_believed_and_costs_nothing() {
    let objects = assorted(30);
    let (_other_dir, _, another_index) = pack_elsewhere(&assorted(12));
    type Damage<'a> = &'a dyn Fn(&Path);
    let damage: [(&str, Damage); 4] = [
        ("checksum", &|index| {
            let mut raw = fs::read(index).unwrap();
            let middle = raw.len() / 2;
            raw[middle] ^= 0x40;
            fs::write(index, &raw).unwrap();
        }),
        ("cut short", &|index| fs::write(index, b"CAVSPIX").unwrap()),
        ("not built for", &|index| {
            fs::copy(&another_index, index).unwrap();
        }),
        ("missing", &|index| fs::remove_file(index).unwrap()),
    ];
    for (expected, break_it) in damage {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let (before, written) = {
            let store = open(&root);
            for (kind, bytes) in &objects {
                store.put_object(*kind, bytes).unwrap();
            }
            store.repack(&RepackOptions::default()).unwrap();
            let before = answers(&store);
            let index = pack_files(&store, "idx").remove(0);
            let written = fs::read(&index).unwrap();
            break_it(&index);
            (before, written)
        };

        let store = open(&root);
        assert_eq!(answers(&store), before, "{expected}");
        let stats = store.pack_stats().unwrap();
        assert!(stats.ignored_packs.is_empty(), "{expected}");
        assert_eq!(stats.packs_without_index.len(), 1, "{expected}");
        assert!(
            stats.packs_without_index[0].1.contains(expected),
            "{expected}: {:?}",
            stats.packs_without_index
        );
        // Nothing is a root here and everything is young, so a collection
        // keeps all thirty for their age — which it can only say if it saw
        // every object the pack holds.
        let report = collect(&store, &|| Ok(Vec::new()), &GcOptions::dry_run()).unwrap();
        assert_eq!(report.kept_by_grace, 30, "{expected}");

        let report = store.repack(&RepackOptions::default()).unwrap();
        assert_eq!(report.indexes_rebuilt, 1, "{expected}");
        assert_eq!(fs::read(&pack_files(&store, "idx")[0]).unwrap(), written);
        for store in [&store, &open(&root)] {
            assert!(store.pack_stats().unwrap().packs_without_index.is_empty());
            assert_eq!(&answers(store), &before, "{expected}");
        }
    }
}

/// A crash mid-append leaves part of a tombstone. The whole records before
/// it still count, the torn one does not, and nothing else is disturbed.
#[test]
fn a_tombstone_file_cut_short_loses_only_its_last_removal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let objects = assorted(20);
    let ids: Vec<ObjectId> = {
        let store = open(&root);
        let ids: Vec<ObjectId> = objects
            .iter()
            .map(|(kind, bytes)| store.put_object(*kind, bytes).unwrap())
            .collect();
        store.repack(&RepackOptions::default()).unwrap();
        for id in &ids[..3] {
            assert!(store.remove_object(id).unwrap());
        }
        ids
    };
    let tombstones = pack_files(&open(&root), "del").remove(0);
    let raw = fs::read(&tombstones).unwrap();
    for cut in [1, raw.len() / 3 - 1] {
        fs::write(&tombstones, &raw[..raw.len() - cut]).unwrap();
        let store = open(&root);
        assert!(!store.has_object(&ids[0]).unwrap());
        assert!(!store.has_object(&ids[1]).unwrap());
        assert_eq!(store.get_object(&ids[2]).unwrap().bytes, objects[2].1);
        assert_eq!(store.object_count().unwrap(), 18);
        assert!(store.verify_all().unwrap().is_clean());
    }
    // Emptied entirely, or filled with something else: nothing is buried,
    // nothing is lost.
    fs::write(&tombstones, b"").unwrap();
    assert_eq!(open(&root).object_count().unwrap(), 20);
    fs::write(&tombstones, vec![0x5a; raw.len()]).unwrap();
    assert_eq!(answers(&open(&root)).count, 20);

    // And the file is usable again afterwards.
    fs::write(&tombstones, &raw[..raw.len() - 1]).unwrap();
    let store = open(&root);
    assert!(store.remove_object(&ids[2]).unwrap());
    assert!(store.remove_object(&ids[5]).unwrap());
    let store = open(&root);
    assert_eq!(store.object_count().unwrap(), 16);
    for gone in [0, 1, 2, 5] {
        assert!(!store.has_object(&ids[gone]).unwrap());
    }
    store.compact_packs(&CompactOptions::forced()).unwrap();
    assert_eq!(answers(&open(&root)).count, 16);
}

/// A corrupt record in a pack is an error for that object, exactly as a
/// corrupt loose file is, and for no other.
#[test]
fn a_flipped_byte_inside_a_pack_is_caught_on_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let payloads: Vec<Vec<u8>> = (0..12u8)
        .map(|i| {
            (0..600u32)
                .map(|j| (j as u8) ^ i.wrapping_mul(37))
                .collect()
        })
        .collect();
    let ids: Vec<ObjectId> = {
        let store = open(&root);
        let ids = payloads
            .iter()
            .map(|bytes| store.put_object(ObjectKind::Chunk, bytes).unwrap())
            .collect();
        store.repack(&RepackOptions::default()).unwrap();
        ids
    };
    let pack = pack_files(&open(&root), "pack").remove(0);
    let mut raw = fs::read(&pack).unwrap();
    let victim = 5;
    let at = raw
        .windows(payloads[victim].len())
        .position(|window| window == payloads[victim])
        .unwrap();
    raw[at + 300] ^= 0x08;
    fs::write(&pack, &raw).unwrap();

    let store = open(&root);
    assert!(matches!(
        store.get_object(&ids[victim]),
        Err(ObjectError::IdMismatch { .. })
    ));
    assert!(store.verify_object(&ids[victim]).is_err());
    for (index, id) in ids.iter().enumerate() {
        if index != victim {
            assert_eq!(store.get_object(id).unwrap().bytes, payloads[index]);
        }
    }
    let sweep = store.verify_all().unwrap();
    assert_eq!(sweep.failures.len(), 1);
    assert_eq!(sweep.failures[0].0, ids[victim]);
    assert_eq!(sweep.checked, 11);

    // A compaction does not launder the damage into a pack with a clean
    // checksum, and does not throw the damaged pack away either.
    let report = store.compact_packs(&CompactOptions::forced()).unwrap();
    assert_eq!(report.damaged.len(), 1);
    assert_eq!(report.damaged[0].0, ids[victim]);
    assert_eq!(report.packs_rewritten, 0);
    assert!(pack.exists());
    assert!(store.get_object(&ids[victim]).is_err());
    for (index, id) in ids.iter().enumerate() {
        if index != victim {
            assert_eq!(store.get_object(id).unwrap().bytes, payloads[index]);
        }
    }

    // Storing the object again is the repair: the loose copy is read first,
    // and a repack then finds the packed copy wanting and packs the sound
    // one.
    store
        .put_object(ObjectKind::Chunk, &payloads[victim])
        .unwrap();
    assert_eq!(
        store.get_object(&ids[victim]).unwrap().bytes,
        payloads[victim]
    );
    store.repack(&RepackOptions::default()).unwrap();
    assert!(loose_files(&store).is_empty());
    let report = store.compact_packs(&CompactOptions::forced()).unwrap();
    assert!(report.damaged.is_empty());
    for store in [&store, &open(&root)] {
        assert!(store.verify_all().unwrap().is_clean());
        assert_eq!(answers(store).count, 12);
    }
}

/// Collection over a store that is partly packed, partly loose and partly
/// both: exactly the unreachable objects go, and nothing reachable does.
#[test]
fn a_collection_over_a_packed_store_removes_exactly_what_is_unreachable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);

    let kept_packed = write_generation(&store, "kept and packed", 12);
    let orphan_packed = write_generation(&store, "orphan and packed", 12);
    store.repack(&RepackOptions::default()).unwrap();
    let kept_second = write_generation(&store, "kept in the second pack", 12);
    let orphan_second = write_generation(&store, "orphan in the second pack", 12);
    // A chunk two generations share, one of them an orphan.
    let shared = store.put_object(ObjectKind::Chunk, b"shared").unwrap();
    let tree_of = |label: &str| {
        store
            .put_envelope(
                &ObjectEnvelope::new(ObjectKind::Tree, vec![shared], label.as_bytes().to_vec())
                    .unwrap(),
            )
            .unwrap()
    };
    let (kept_tree, orphan_tree) = (tree_of("kept"), tree_of("orphan"));
    store.repack(&RepackOptions::default()).unwrap();
    let kept_loose = write_generation(&store, "kept and loose", 12);
    let orphan_loose = write_generation(&store, "orphan and loose", 12);
    // And one orphan that is in a pack and loose at once.
    store
        .put_object(ObjectKind::Chunk, b"orphan and packed chunk 0")
        .unwrap();
    assert_eq!(store.pack_stats().unwrap().packs, 2);

    let roots = vec![kept_packed, kept_second, kept_tree, kept_loose];
    let all: BTreeSet<ObjectId> = store.list_objects().unwrap().into_iter().collect();
    let reachable: BTreeSet<ObjectId> = walk_reachable(&store, &roots, WalkOptions::default())
        .unwrap()
        .into_iter()
        .map(|visit| visit.id)
        .collect();
    assert_eq!(reachable.len(), 3 * 14 + 2);
    let unreachable: Vec<ObjectId> = all.difference(&reachable).copied().collect();
    assert_eq!(unreachable.len(), 3 * 14 + 1);

    // With a grace period, a store this fresh loses nothing.
    let cautious = collect(&store, &|| Ok(roots.clone()), &GcOptions::default()).unwrap();
    assert!(cautious.removed.is_empty());
    assert_eq!(cautious.kept_by_grace, unreachable.len() as u64);

    let planned = collect(
        &store,
        &|| Ok(roots.clone()),
        &GcOptions {
            dry_run: true,
            ..no_grace()
        },
    )
    .unwrap();
    assert_eq!(planned.removed, unreachable);
    assert_eq!(store.list_objects().unwrap().len(), all.len());

    let report = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
    assert_eq!(report.removed, unreachable);
    assert_eq!(report.bytes_removed, planned.bytes_removed);
    assert!(report.bytes_removed > 0);
    assert_eq!(report.reachable, reachable.len() as u64);

    for store in [&store, &open(&root)] {
        assert_eq!(
            store.list_objects().unwrap(),
            reachable.iter().copied().collect::<Vec<_>>()
        );
        for id in &unreachable {
            assert!(!store.has_object(id).unwrap());
        }
        for orphan in [orphan_packed, orphan_second, orphan_tree, orphan_loose] {
            assert!(!store.has_object(&orphan).unwrap());
        }
        let walked = walk_reachable(store, &roots, WalkOptions::default()).unwrap();
        assert_eq!(walked.len(), reachable.len());
        assert!(walked.iter().all(|visit| visit.is_present()));
        assert!(store.has_object(&shared).unwrap());
        assert!(store.verify_all().unwrap().is_clean());
    }

    // The bytes go at the next compaction, and nothing else does.
    let before = store.pack_stats().unwrap();
    assert!(before.tombstoned_objects > 0);
    let report = store
        .compact_packs(&CompactOptions::default().with_min_dead_ratio(0.0))
        .unwrap();
    assert_eq!(report.objects_dropped, before.tombstoned_objects);
    assert_eq!(report.bytes_reclaimed, before.tombstoned_bytes);
    assert_eq!(
        store.list_objects().unwrap(),
        reachable.iter().copied().collect::<Vec<_>>()
    );
    // A second collection finds nothing.
    let again = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
    assert!(again.removed.is_empty());
}

/// The graph does not care where an object is kept: a walk, a bundle and an
/// import over a packed store are the same as over a loose one.
#[test]
fn walks_and_bundles_are_the_same_over_a_packed_store() {
    let dir = tempfile::tempdir().unwrap();
    let build = |name: &str| {
        let store = open(&dir.path().join(name));
        let roots: Vec<ObjectId> = (0..4)
            .map(|i| write_generation(&store, &format!("generation {i}"), 20))
            .collect();
        (store, roots)
    };
    let (loose, roots) = build("loose");
    let (packed, same_roots) = build("packed");
    assert_eq!(roots, same_roots);
    // Three packs and a few objects left loose.
    packed
        .repack(&RepackOptions::default().with_max_pack_bytes(1200))
        .unwrap();
    packed
        .put_object(ObjectKind::Chunk, b"generation 0 chunk 3")
        .unwrap();
    assert!(packed.pack_stats().unwrap().packs >= 3);
    assert_eq!(
        packed.list_objects().unwrap(),
        loose.list_objects().unwrap()
    );

    let walk = |store: &FsObjectStore, options: WalkOptions| {
        walk_reachable(store, &roots, options)
            .unwrap()
            .into_iter()
            .map(|visit| (visit.id, visit.depth, visit.node))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        walk(&packed, WalkOptions::default()),
        walk(&loose, WalkOptions::default())
    );
    assert_eq!(walk(&packed, WalkOptions::default()).len(), 4 * 22);
    assert_eq!(
        walk(&packed, WalkOptions::metadata_only()),
        walk(&loose, WalkOptions::metadata_only())
    );

    let bundle_roots: Vec<(ObjectKind, ObjectId)> =
        roots.iter().map(|id| (ObjectKind::Commit, *id)).collect();
    let from_loose = dir.path().join("loose.cavsbundle");
    let from_packed = dir.path().join("packed.cavsbundle");
    let a = create_bundle(
        &loose,
        &bundle_roots,
        &from_loose,
        &BundleOptions::default(),
    )
    .unwrap();
    let b = create_bundle(
        &packed,
        &bundle_roots,
        &from_packed,
        &BundleOptions::default(),
    )
    .unwrap();
    assert_eq!(a, b);
    assert_eq!(
        fs::read(&from_loose).unwrap(),
        fs::read(&from_packed).unwrap()
    );

    // Into an empty store.
    let target = open(&dir.path().join("target"));
    let report = import_bundle(&from_packed, &target, &BundleLimits::default()).unwrap();
    assert_eq!(report.objects_added, 4 * 22);
    assert_eq!(
        target.list_objects().unwrap(),
        loose.list_objects().unwrap()
    );

    // Into a packed store that already has half of it: what is in a pack
    // counts as present, and is not written again.
    let partial = open(&dir.path().join("partial"));
    for i in 0..2 {
        write_generation(&partial, &format!("generation {i}"), 20);
    }
    partial.repack(&RepackOptions::default()).unwrap();
    let report = import_bundle(&from_loose, &partial, &BundleLimits::default()).unwrap();
    assert_eq!(
        (report.objects_added, report.objects_already_present),
        (44, 44)
    );
    assert!(report.is_complete());
    assert_eq!(loose_files(&partial).len(), 44);
    partial.repack(&RepackOptions::default()).unwrap();
    assert_eq!(
        partial.list_objects().unwrap(),
        loose.list_objects().unwrap()
    );
    assert_eq!(
        walk(&partial, WalkOptions::default()),
        walk(&loose, WalkOptions::default())
    );
    for id in loose.list_objects().unwrap() {
        assert_eq!(
            partial.get_object(&id).unwrap(),
            loose.get_object(&id).unwrap()
        );
    }
}

/// The store says which layout it is, and a build is never left guessing at
/// one it does not know.
#[test]
fn the_first_pack_raises_the_store_format() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let info = root.join("info");
    let store = open(&root);
    assert_eq!(store.format(), STORE_FORMAT_V1);
    assert_eq!(fs::read_to_string(&info).unwrap(), "cavs-object-store 1\n");

    // Nothing to pack, nothing to change.
    store.repack(&RepackOptions::default()).unwrap();
    store.compact_packs(&CompactOptions::forced()).unwrap();
    assert_eq!(fs::read_to_string(&info).unwrap(), "cavs-object-store 1\n");
    assert!(!root.join("packs").exists());

    let id = store.put_object(ObjectKind::Tree, b"packed").unwrap();
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(store.format(), STORE_FORMAT_V2);
    assert_eq!(fs::read_to_string(&info).unwrap(), "cavs-object-store 2\n");
    assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);
    drop(store);

    let store = open(&root);
    assert_eq!(store.format(), STORE_FORMAT_V2);
    assert_eq!(store.get_object(&id).unwrap().bytes, b"packed");
    // It stays at 2 even when the last pack is gone: lowering it would be a
    // second thing to get wrong for nothing.
    store.remove_object(&id).unwrap();
    store.compact_packs(&CompactOptions::default()).unwrap();
    assert!(pack_files(&store, "pack").is_empty());
    assert_eq!(open(&root).format(), STORE_FORMAT_V2);
    drop(store);

    fs::write(&info, "cavs-object-store 3\n").unwrap();
    assert!(matches!(
        FsObjectStore::open(&root),
        Err(ObjectError::UnsupportedFormat(3))
    ));
    fs::write(&info, "cavs-object-store 65535\n").unwrap();
    assert!(matches!(
        FsObjectStore::open(&root),
        Err(ObjectError::UnsupportedFormat(65535))
    ));
    // Anything else is what the first build may have left, and it never read
    // the file: the store opens as the store it always was.
    for first_build in [
        "something else entirely\n",
        "cavs-object-store 0\n",
        "cavs-object-store two\n",
        "",
        "cavs-obj",
        "cavs-object-store 1",
        "\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        "cavs-object-store 1 \n# a note\n",
    ] {
        fs::write(&info, first_build).unwrap();
        assert_eq!(
            FsObjectStore::open(&root).unwrap().format(),
            STORE_FORMAT_V1,
            "{first_build:?}"
        );
    }
    fs::write(&info, "cavs-object-store 2\n").unwrap();
    assert_eq!(
        FsObjectStore::open(&root).unwrap().format(),
        STORE_FORMAT_V2
    );
}

/// Random sequences of everything a store can be asked to do, checked after
/// every step against a map that does the same thing the obvious way.
#[test]
fn random_operations_agree_with_a_model() {
    let universe = assorted(48);
    let ids: Vec<ObjectId> = universe
        .iter()
        .map(|(kind, bytes)| ObjectId::compute(*kind, bytes))
        .collect();

    for seed in 1..=4u64 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let mut store = open(&root);
        // A handle that never maintains anything and is never reopened: it
        // has to find every object the first one keeps.
        let witness = open(&root);
        let mut model: BTreeMap<ObjectId, usize> = BTreeMap::new();
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let mut history: Vec<String> = Vec::new();

        for step in 0..170 {
            let action = match rng.below(100) {
                0..=37 => {
                    let pick = rng.below(universe.len());
                    let (kind, bytes) = &universe[pick];
                    assert_eq!(store.put_object(*kind, bytes).unwrap(), ids[pick]);
                    model.insert(ids[pick], pick);
                    format!("put {pick}")
                }
                38..=55 => {
                    let pick = rng.below(universe.len());
                    let was_there = model.remove(&ids[pick]).is_some();
                    assert_eq!(
                        store.remove_object(&ids[pick]).unwrap(),
                        was_there,
                        "seed {seed} step {step}: remove {pick}"
                    );
                    format!("remove {pick}")
                }
                56..=67 => {
                    let limit = [1500, 6000, 256 << 20][rng.below(3)];
                    let report = store
                        .repack(&RepackOptions::default().with_max_pack_bytes(limit))
                        .unwrap();
                    assert!(report.skipped.is_empty());
                    assert!(loose_files(&store).is_empty());
                    format!("repack {limit}")
                }
                68..=79 => {
                    let options = match rng.below(4) {
                        0 => CompactOptions::default(),
                        1 => CompactOptions::forced(),
                        2 => CompactOptions::default().folding_packs_under(1 << 20),
                        _ => CompactOptions::forced().with_max_pack_bytes(900),
                    };
                    let report = store.compact_packs(&options).unwrap();
                    assert!(report.damaged.is_empty());
                    format!("compact {options:?}")
                }
                80..=82 => {
                    let report = store.unpack(&UnpackOptions::default()).unwrap();
                    assert!(report.damaged.is_empty());
                    assert_eq!(report.format, STORE_FORMAT_V1);
                    assert!(pack_files(&store, "pack").is_empty());
                    "unpack".to_string()
                }
                83..=85 => {
                    // An index lost or damaged costs nothing.
                    let indexes = pack_files(&store, "idx");
                    if let Some(index) = indexes.get(rng.below(indexes.len().max(1))) {
                        if rng.below(2) == 0 {
                            fs::remove_file(index).unwrap();
                        } else {
                            let mut raw = fs::read(index).unwrap();
                            let at = rng.below(raw.len());
                            raw[at] ^= 0x20;
                            fs::write(index, &raw).unwrap();
                        }
                    }
                    "break an index".to_string()
                }
                86..=88 => {
                    // Objects stored again after they were packed, and the
                    // power cut that leaves their loose copies empty.
                    store.repack(&RepackOptions::default()).unwrap();
                    let held: Vec<usize> = model.values().copied().collect();
                    for _ in 0..held.len().min(3) {
                        let pick = held[rng.below(held.len())];
                        let (kind, bytes) = &universe[pick];
                        store.put_object(*kind, bytes).unwrap();
                        fs::write(loose_path(&store, &ids[pick]), b"").unwrap();
                    }
                    "tear loose copies".to_string()
                }
                89..=94 => {
                    drop(store);
                    store = open(&root);
                    "reopen".to_string()
                }
                _ => {
                    // Age everything by a different amount, so that loose
                    // copies end up on both sides of the packs that hold
                    // them.
                    for path in loose_files(&store) {
                        backdate(&path, Duration::from_secs(rng.below(7200) as u64));
                    }
                    for path in pack_files(&store, "pack") {
                        backdate(&path, Duration::from_secs(rng.below(7200) as u64));
                    }
                    "age".to_string()
                }
            };
            let rearranged = !action.starts_with("put");
            history.push(action);
            let context = || {
                let recent = &history[history.len().saturating_sub(12)..];
                format!("seed {seed} step {step}, after {recent:?}")
            };

            assert_eq!(
                store.list_objects().unwrap(),
                model.keys().copied().collect::<Vec<_>>(),
                "{}",
                context()
            );
            assert_eq!(store.object_count().unwrap(), model.len() as u64);
            for (pick, id) in ids.iter().enumerate() {
                let expected = model.contains_key(id);
                assert_eq!(store.has_object(id).unwrap(), expected, "{}", context());
                // The two paths the graph and the collector use, on the
                // steps that changed what is where.
                if rearranged {
                    assert_eq!(
                        store.lookup(id).unwrap().is_some(),
                        expected,
                        "{}",
                        context()
                    );
                    assert_eq!(
                        store.object_written_at(id).unwrap().is_some(),
                        expected,
                        "{}",
                        context()
                    );
                }
                match store.get_object(id) {
                    Ok(object) => {
                        assert!(expected, "{}", context());
                        assert_eq!(
                            (object.kind, &object.bytes),
                            (universe[pick].0, &universe[pick].1)
                        );
                    }
                    Err(ObjectError::NotFound(_)) => assert!(!expected, "{}", context()),
                    Err(e) => panic!("{e}: {}", context()),
                }
                if expected {
                    assert_eq!(
                        witness.get_object(id).unwrap().bytes,
                        universe[pick].1,
                        "the second handle lost {pick}: {}",
                        context()
                    );
                }
            }
            if step % 13 == 0 {
                let sweep = store.verify_all().unwrap();
                assert!(sweep.is_clean(), "{}", context());
                assert_eq!(sweep.checked, model.len() as u64);
                let stats = store.pack_stats().unwrap();
                assert!(stats.loose_objects + stats.packed_objects >= model.len() as u64);
                assert_eq!(
                    witness.list_objects().unwrap(),
                    model.keys().copied().collect::<Vec<_>>(),
                    "{}",
                    context()
                );
            }
        }
    }
}

/// Not a test of anything: a measurement, run by hand.
///
/// `cargo test --release -p cavs-object --test packs -- --ignored --nocapture`
#[test]
#[ignore = "a measurement over 200,000 objects; run it by hand"]
fn measure_packing_two_hundred_thousand_small_objects() {
    const OBJECTS: u32 = 200_000;
    const READS: usize = 20_000;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = FsObjectStore::open(&root).unwrap();

    let started = Instant::now();
    let mut rng = Rng(0x00c0_ffee);
    let mut ids = Vec::with_capacity(OBJECTS as usize);
    let mut bytes_stored = 0u64;
    for i in 0..OBJECTS {
        let mut body = vec![0u8; 64 + rng.below(448)];
        for (j, byte) in body.iter_mut().enumerate() {
            *byte = (i as u8).wrapping_add(j as u8);
        }
        body[..4].copy_from_slice(&i.to_le_bytes());
        bytes_stored += body.len() as u64;
        ids.push(store.put_object(ObjectKind::Chunk, &body).unwrap());
    }
    let writing = started.elapsed();
    let sample: Vec<ObjectId> = (0..READS).map(|_| ids[rng.below(ids.len())]).collect();
    let time_reads = |store: &FsObjectStore| {
        // Once to warm whatever caches there are, once to measure.
        for id in &sample {
            store.get_object(id).unwrap();
        }
        let started = Instant::now();
        for id in &sample {
            store.get_object(id).unwrap();
        }
        started.elapsed() / READS as u32
    };
    let time_listing = |store: &FsObjectStore| {
        let started = Instant::now();
        assert_eq!(store.list_objects().unwrap().len(), OBJECTS as usize);
        started.elapsed()
    };

    let loose_before = loose_files(&store).len();
    let read_loose = time_reads(&store);
    let list_loose = time_listing(&store);

    let started = Instant::now();
    let report = store.repack(&RepackOptions::default()).unwrap();
    let repacking = started.elapsed();
    assert_eq!(report.objects_packed, u64::from(OBJECTS));
    assert!(report.skipped.is_empty());

    let loose_after = loose_files(&store).len();
    let stats = store.pack_stats().unwrap();
    let read_packed = time_reads(&store);
    let list_packed = time_listing(&store);
    let started = Instant::now();
    let reopened = FsObjectStore::open(&root).unwrap();
    reopened.get_object(&ids[0]).unwrap();
    let opening = started.elapsed();
    let index_bytes: u64 = pack_files(&store, "idx")
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum();

    println!("objects                {OBJECTS} ({bytes_stored} bytes of payload)");
    println!("written loose in       {writing:.2?}");
    println!("loose files            {loose_before} before, {loose_after} after");
    println!(
        "files after            {} packs, {} indexes",
        pack_files(&store, "pack").len(),
        pack_files(&store, "idx").len()
    );
    println!(
        "pack bytes             {} (+ {index_bytes} of index)",
        stats.pack_bytes
    );
    println!("repack                 {repacking:.2?}");
    println!("random read, loose     {read_loose:.2?}");
    println!("random read, packed    {read_packed:.2?}");
    println!("list, loose            {list_loose:.2?}");
    println!("list, packed           {list_packed:.2?}");
    println!("open + first read      {opening:.2?}");
    assert_eq!(loose_after, 0);
}
