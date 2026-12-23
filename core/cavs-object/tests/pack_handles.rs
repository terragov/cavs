//! A store that is read while its objects move, and a store opened twice.
//!
//! A repack takes objects out of loose files and puts them in a pack; an
//! unpack takes them back. An object is in the store the whole time, and a
//! reader has to find it the whole time, wherever it looks first. A second
//! handle on the same directory sees none of this happen and has to notice
//! it from the files: a pack published again under the name it had, an `info`
//! file another handle rewrote.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cavs_object::{
    collect, CompactOptions, Durability, FsObjectStore, GcOptions, GraphSource, ObjectEnvelope,
    ObjectError, ObjectId, ObjectKind, ObjectStore, RepackOptions, UnpackOptions,
};

fn open(root: &Path) -> FsObjectStore {
    FsObjectStore::open(root)
        .unwrap()
        .with_durability(Durability::Never)
}

fn loose_path(store: &FsObjectStore, id: &ObjectId) -> PathBuf {
    let hex = id.to_hex();
    store.root().join("loose").join(&hex[..2]).join(&hex[2..])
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

fn backdate(path: &Path, age: Duration) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

/// How long the tests that race threads against each other run. A few
/// seconds finds what they were written to find; `CAVS_OBJECT_RACE_SECONDS`
/// and `CAVS_OBJECT_RACE_THREADS` ask for more.
fn race() -> (usize, Duration) {
    let number = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    (
        number("CAVS_OBJECT_RACE_THREADS", 24) as usize,
        Duration::from_secs(number("CAVS_OBJECT_RACE_SECONDS", 3)),
    )
}

/// Every read of an object asks two places, and a repack and an unpack move
/// the object from one to the other. Asking the first before the move and
/// the second after it finds the object in neither. No read may report that.
#[test]
fn a_reader_never_misses_an_object_that_is_moving_between_loose_and_packed() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    let ids: Vec<ObjectId> = (0..3u32)
        .map(|i| {
            store
                .put_object(ObjectKind::Chunk, format!("object {i}").as_bytes())
                .unwrap()
        })
        .collect();
    let (threads, duration) = race();
    let stop = AtomicBool::new(false);
    let misses = AtomicU64::new(0);
    let errors = AtomicU64::new(0);
    let reads = AtomicU64::new(0);
    let mut cycles = 0u64;

    std::thread::scope(|scope| {
        for reader in 0..threads {
            let (store, ids) = (&store, &ids);
            let (stop, misses, errors, reads) = (&stop, &misses, &errors, &reads);
            scope.spawn(move || {
                let mut n = reader;
                while !stop.load(Ordering::Relaxed) {
                    n += 1;
                    let id = &ids[n % ids.len()];
                    let found = match n % 4 {
                        0 => match store.get_object(id) {
                            Ok(_) => Ok(true),
                            Err(ObjectError::NotFound(_)) => Ok(false),
                            Err(e) => Err(e),
                        },
                        1 => store.has_object(id),
                        2 => store.lookup(id).map(|node| node.is_some()),
                        _ => store.object_written_at(id).map(|written| written.is_some()),
                    };
                    match found {
                        Ok(true) => {}
                        Ok(false) => {
                            misses.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("a read failed: {e}");
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    reads.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        let started = Instant::now();
        while started.elapsed() < duration {
            store.repack(&RepackOptions::default()).unwrap();
            store.unpack(&UnpackOptions::default()).unwrap();
            cycles += 1;
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert!(cycles > 0 && reads.load(Ordering::Relaxed) > 0);
    assert_eq!(
        (
            misses.load(Ordering::Relaxed),
            errors.load(Ordering::Relaxed)
        ),
        (0, 0),
        "over {cycles} cycles and {} reads",
        reads.load(Ordering::Relaxed)
    );
    for id in &ids {
        assert!(store.get_object(id).is_ok());
    }
}

/// Collections running while the same store is repacked, compacted and
/// unpacked. Whatever a root reaches is never removed, and never reported
/// missing.
#[test]
fn a_collection_never_takes_what_a_root_reaches_while_the_store_is_rearranged() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    let chunks: Vec<ObjectId> = (0..6u32)
        .map(|i| {
            store
                .put_object(ObjectKind::Chunk, format!("chunk {i}").as_bytes())
                .unwrap()
        })
        .collect();
    let tree = store
        .put_envelope(
            &ObjectEnvelope::new(ObjectKind::Tree, chunks.clone(), b"t".to_vec()).unwrap(),
        )
        .unwrap();
    let commit = store
        .put_envelope(&ObjectEnvelope::new(ObjectKind::Commit, vec![tree], b"c".to_vec()).unwrap())
        .unwrap();
    let mut all = chunks.clone();
    all.extend([tree, commit]);
    for id in &all {
        backdate(&loose_path(&store, id), Duration::from_secs(3600));
    }
    let (threads, duration) = race();
    let stop = AtomicBool::new(false);
    let removed = AtomicU64::new(0);
    let missing = AtomicU64::new(0);
    let errors = AtomicU64::new(0);

    std::thread::scope(|scope| {
        for _ in 0..threads.min(8) {
            let store = &store;
            let (stop, removed, missing, errors) = (&stop, &removed, &missing, &errors);
            scope.spawn(move || {
                let options = GcOptions::default().with_grace(Duration::from_secs(600));
                let roots = vec![commit];
                while !stop.load(Ordering::Relaxed) {
                    match collect(store, &|| Ok(roots.clone()), &options) {
                        Ok(report) => {
                            removed.fetch_add(report.removed.len() as u64, Ordering::Relaxed);
                            missing.fetch_add(report.missing_roots.len() as u64, Ordering::Relaxed);
                        }
                        Err(e) => {
                            eprintln!("a collection failed: {e}");
                            errors.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    // The lock a collection holds is not a fair one. Without
                    // a pause the collections would hand it to each other and
                    // the store would not be rearranged at all.
                    std::thread::sleep(Duration::from_millis(1));
                }
            });
        }
        let started = Instant::now();
        while started.elapsed() < duration {
            store.repack(&RepackOptions::default()).unwrap();
            store.compact_packs(&CompactOptions::forced()).unwrap();
            store.unpack(&UnpackOptions::default()).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(
        (
            removed.load(Ordering::Relaxed),
            missing.load(Ordering::Relaxed),
            errors.load(Ordering::Relaxed)
        ),
        (0, 0, 0)
    );
    for id in &all {
        assert!(store.get_object(id).is_ok());
    }
}

/// An object stored again after it was packed is packed again, and the pack
/// that comes out can be the very one it was in: the same objects, so the
/// same name. It is published over the old one with a younger timestamp. A
/// handle that had the old file open has to read the age of the new one —
/// the old file says the object has not been wanted for hours.
#[test]
fn a_second_handle_reads_the_age_of_the_pack_now_under_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let first = open(&root);
    let id = first.put_object(ObjectKind::Chunk, b"x").unwrap();
    backdate(&loose_path(&first, &id), Duration::from_secs(5 * 3600));
    first.repack(&RepackOptions::default()).unwrap();
    let packs = pack_files(&first, "pack");
    assert_eq!(packs.len(), 1);

    // The second handle reads the packs, and keeps them open.
    let second = open(&root);
    assert!(second.has_object(&id).unwrap());
    let old = second.object_written_at(&id).unwrap().unwrap();
    assert!(old.elapsed().unwrap() > Duration::from_secs(4 * 3600));

    // Stored again, by a transaction that has not published yet, and packed.
    std::thread::sleep(Duration::from_millis(200));
    first.put_object(ObjectKind::Chunk, b"x").unwrap();
    let report = first.repack(&RepackOptions::default()).unwrap();
    assert_eq!(report.objects_repacked, 1);
    assert_eq!(pack_files(&first, "pack"), packs, "the same name");
    assert!(!loose_path(&first, &id).exists());
    let fresh = first.object_written_at(&id).unwrap().unwrap();
    assert!(fresh.elapsed().unwrap() < Duration::from_secs(60));

    assert_eq!(second.object_written_at(&id).unwrap(), Some(fresh));
    // The default grace is two hours.
    let report = collect(&second, &|| Ok(Vec::new()), &GcOptions::default()).unwrap();
    assert!(
        report.removed.is_empty(),
        "an object stored a moment ago was collected"
    );
    assert_eq!(report.kept_by_grace, 1);
    assert_eq!(first.get_object(&id).unwrap().bytes, b"x");
    assert_eq!(second.get_object(&id).unwrap().bytes, b"x");
}

/// A handle remembers what `info` said when it last looked. Another handle
/// that unpacks the store writes it back to format 1, and the first one then
/// publishing a pack on the strength of what it remembers would leave a
/// store that says it has no packs with its only copy of an object in one.
#[test]
fn publishing_a_pack_reads_the_format_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let info = || fs::read_to_string(root.join("info")).unwrap();
    let first = open(&root);
    first.put_object(ObjectKind::Chunk, b"first").unwrap();
    first.repack(&RepackOptions::default()).unwrap();
    assert_eq!(first.format(), 2);

    let second = open(&root);
    let report = second.unpack(&UnpackOptions::default()).unwrap();
    assert_eq!(report.format, 1);
    assert_eq!(info(), "cavs-object-store 1\n");

    let id = first.put_object(ObjectKind::Chunk, b"second").unwrap();
    first.repack(&RepackOptions::default()).unwrap();
    assert!(!loose_path(&first, &id).exists());
    assert_eq!(pack_files(&first, "pack").len(), 1);
    assert_eq!(info(), "cavs-object-store 2\n");
    assert_eq!(first.format(), 2);

    // And the other way round: the handle that unpacked remembers format 1,
    // and unpacking again finds a store that is at 2.
    let report = second.unpack(&UnpackOptions::default()).unwrap();
    assert_eq!(report.format, 1);
    assert_eq!(info(), "cavs-object-store 1\n");
    assert_eq!(second.get_object(&id).unwrap().bytes, b"second");
}
