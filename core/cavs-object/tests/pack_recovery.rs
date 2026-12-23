//! What a store does when something around its packs is wrong: a pack that
//! cannot be read, a loose copy cut short in front of a packed one, an index
//! that went missing, an `info` file nobody ever read, a build from before
//! packs. None of them may turn into an object quietly reported absent, and
//! none into a deletion.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use cavs_object::{
    collect, CompactOptions, Durability, FsObjectStore, GcOptions, GraphSource, ObjectEnvelope,
    ObjectError, ObjectId, ObjectKind, ObjectStore, RepackOptions, UnpackOptions, STORE_FORMAT_V1,
    STORE_FORMAT_V2,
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

fn loose_files(store: &FsObjectStore) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in fs::read_dir(store.root().join("loose")).unwrap() {
        for entry in fs::read_dir(shard.unwrap().path()).unwrap() {
            out.push(entry.unwrap().path());
        }
    }
    out.sort();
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

fn backdate(path: &Path, age: Duration) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - age)
        .unwrap();
}

fn no_grace() -> GcOptions {
    GcOptions::default().with_grace(Duration::ZERO)
}

fn unreadable_pack<T: std::fmt::Debug>(result: Result<T, ObjectError>) -> bool {
    matches!(result, Err(ObjectError::UnreadablePack { .. }))
}

/// A commit in one pack and everything it reaches in another, with an
/// object nothing refers to in the first pack and one more left loose.
struct TwoPacks {
    chunks: Vec<ObjectId>,
    tree: ObjectId,
    commit: ObjectId,
    packed_orphan: ObjectId,
    loose_orphan: ObjectId,
    /// The pack that holds the commit and nothing else: its pack file, its
    /// index, and where its tombstones would be.
    pack: PathBuf,
    index: PathBuf,
    tombstones: PathBuf,
}

impl TwoPacks {
    fn write(root: &Path) -> TwoPacks {
        let store = open(root);
        let chunks: Vec<ObjectId> = (0..8)
            .map(|i| {
                store
                    .put_object(ObjectKind::Chunk, format!("chunk {i}").as_bytes())
                    .unwrap()
            })
            .collect();
        let tree = store
            .put_envelope(
                &ObjectEnvelope::new(ObjectKind::Tree, chunks.clone(), b"tree".to_vec()).unwrap(),
            )
            .unwrap();
        let packed_orphan = store
            .put_object(ObjectKind::Chunk, b"packed, and nothing refers to it")
            .unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        let first = pack_files(&store, "pack");

        let commit = store
            .put_envelope(
                &ObjectEnvelope::new(ObjectKind::Commit, vec![tree], b"commit".to_vec()).unwrap(),
            )
            .unwrap();
        store.repack(&RepackOptions::default()).unwrap();
        let pack = pack_files(&store, "pack")
            .into_iter()
            .find(|path| !first.contains(path))
            .unwrap();
        let loose_orphan = store
            .put_object(ObjectKind::Chunk, b"loose, and nothing refers to it")
            .unwrap();
        for path in loose_files(&store)
            .into_iter()
            .chain(pack_files(&store, "pack"))
        {
            backdate(&path, Duration::from_secs(3600));
        }
        TwoPacks {
            chunks,
            tree,
            commit,
            packed_orphan,
            loose_orphan,
            index: pack.with_extension("idx"),
            tombstones: pack.with_extension("del"),
            pack,
        }
    }

    fn reachable(&self) -> Vec<ObjectId> {
        let mut all = self.chunks.clone();
        all.push(self.tree);
        all.push(self.commit);
        all
    }
}

/// While a pack cannot be read, the store does not know what it holds. So an
/// object it does not find is an error and not an absence, nothing at all is
/// deleted — not by a collection, a repack, a compaction, an unpack or a
/// removal — and the moment the pack can be read again, it is.
#[test]
fn a_pack_that_cannot_be_read_is_an_error_and_never_an_absence() {
    type Damage<'a> = &'a dyn Fn(&TwoPacks) -> bool;
    let flip = |path: &Path, at: usize| {
        let mut raw = fs::read(path).unwrap();
        raw[at] ^= 0x10;
        fs::write(path, &raw).unwrap();
    };
    let damage: [(&str, Damage); 5] = [
        ("its index and its pack file both damaged", &|fixture| {
            flip(&fixture.index, 60);
            flip(&fixture.pack, 30);
            true
        }),
        ("its pack file gone", &|fixture| {
            fs::remove_file(&fixture.pack).unwrap();
            true
        }),
        ("its pack file cut short and no index", &|fixture| {
            let raw = fs::read(&fixture.pack).unwrap();
            fs::write(&fixture.pack, &raw[..raw.len() - 9]).unwrap();
            fs::remove_file(&fixture.index).unwrap();
            true
        }),
        ("its tombstones unreadable", &|fixture| {
            fs::create_dir(&fixture.tombstones).unwrap();
            true
        }),
        ("its pack file not allowed to be opened", &|fixture| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&fixture.pack, fs::Permissions::from_mode(0o000)).unwrap();
                // Whoever may open anything is not stopped by this.
                fs::File::open(&fixture.pack).is_err()
            }
            #[cfg(not(unix))]
            {
                let _ = fixture;
                false
            }
        }),
    ];

    for (what, break_it) in damage {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        let fixture = TwoPacks::write(&root);
        let sound: Vec<(PathBuf, Vec<u8>)> = [&fixture.pack, &fixture.index]
            .into_iter()
            .map(|path| (path.clone(), fs::read(path).unwrap()))
            .collect();
        if !break_it(&fixture) {
            continue;
        }

        let store = open(&root);
        let absent = ObjectId::from_blake3([0xab; 32]);
        // What the pack holds, and what nobody holds: neither is "not found".
        assert!(unreadable_pack(store.get_object(&fixture.commit)), "{what}");
        assert!(unreadable_pack(store.has_object(&fixture.commit)), "{what}");
        assert!(unreadable_pack(store.lookup(&fixture.commit)), "{what}");
        assert!(unreadable_pack(store.get_object(&absent)), "{what}");
        assert!(unreadable_pack(store.has_object(&absent)), "{what}");
        match store.get_object(&fixture.commit) {
            Err(ObjectError::UnreadablePack { pack, .. }) => assert_eq!(
                Some(pack.as_str()),
                fixture.pack.file_name().and_then(|name| name.to_str())
            ),
            other => panic!("{what}: {other:?}"),
        }
        // What the other pack and the loose files hold is read as ever.
        for id in fixture.chunks.iter().chain([&fixture.tree]) {
            assert!(store.get_object(id).is_ok(), "{what}");
        }
        assert!(store.get_object(&fixture.loose_orphan).is_ok());
        // Nor is a list with that pack's objects left out the store's list.
        assert!(unreadable_pack(store.list_objects()), "{what}");
        assert!(unreadable_pack(store.object_count()), "{what}");
        let stats = store.pack_stats().unwrap();
        assert_eq!(stats.ignored_packs.len(), 1, "{what}");
        let sweep = store.verify_all().unwrap();
        assert!(!sweep.is_clean(), "{what}");
        assert_eq!(sweep.ignored_packs, stats.ignored_packs, "{what}");
        assert!(sweep.failures.is_empty(), "{what}");

        // Nothing that deletes will run.
        let loose_before = loose_files(&store);
        let packs_before = pack_files(&store, "pack");
        let roots = vec![fixture.commit];
        assert!(unreadable_pack(collect(
            &store,
            &|| Ok(roots.clone()),
            &no_grace()
        )));
        assert!(unreadable_pack(collect(
            &store,
            &|| Ok(Vec::new()),
            &no_grace()
        )));
        assert!(unreadable_pack(store.repack(&RepackOptions::default())));
        assert!(unreadable_pack(
            store.compact_packs(&CompactOptions::forced())
        ));
        assert!(unreadable_pack(store.unpack(&UnpackOptions::default())));
        assert!(unreadable_pack(store.remove_object(&fixture.packed_orphan)));
        assert!(unreadable_pack(store.remove_object(&fixture.loose_orphan)));
        assert_eq!(loose_files(&store), loose_before, "{what}");
        assert_eq!(pack_files(&store, "pack"), packs_before, "{what}");
        assert!(store.get_object(&fixture.packed_orphan).is_ok(), "{what}");
        assert!(pack_files(&store, "del").iter().all(|path| path.is_dir()));

        // Writing does not wait on any of this.
        let written = store
            .put_object(ObjectKind::Chunk, b"stored meanwhile")
            .unwrap();
        assert_eq!(
            store.get_object(&written).unwrap().bytes,
            b"stored meanwhile"
        );

        // Put right, the very handle that was refused reads the pack: what
        // was wrong is asked again at the next lookup, not remembered.
        if fixture.tombstones.is_dir() {
            fs::remove_dir(&fixture.tombstones).unwrap();
        }
        for (path, bytes) in &sound {
            #[cfg(unix)]
            if path.exists() {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            }
            fs::write(path, bytes).unwrap();
        }
        assert_eq!(
            store.get_object(&fixture.commit).unwrap().bytes,
            ObjectEnvelope::new(ObjectKind::Commit, vec![fixture.tree], b"commit".to_vec())
                .unwrap()
                .canonical_bytes(),
            "{what}"
        );
        assert!(!store.has_object(&absent).unwrap(), "{what}");
        assert!(store.pack_stats().unwrap().ignored_packs.is_empty());

        // And a collection now deletes exactly what nothing reaches.
        backdate(&loose_path(&store, &written), Duration::from_secs(3600));
        let report = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
        assert_eq!(report.reachable, 10, "{what}");
        assert!(report.missing_roots.is_empty());
        let mut removed = report.removed.clone();
        removed.sort();
        let mut expected = vec![fixture.packed_orphan, fixture.loose_orphan, written];
        expected.sort();
        assert_eq!(removed, expected, "{what}");
        for id in fixture.reachable() {
            assert!(store.get_object(&id).is_ok(), "{what}");
        }
    }
}

/// One flipped bit in the index of the pack that holds the root. A collection
/// that took that pack for absent would find nothing reachable and delete the
/// tree and every chunk out of the other pack.
#[test]
fn a_collection_keeps_what_a_root_behind_a_damaged_index_reaches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let fixture = TwoPacks::write(&root);
    let mut raw = fs::read(&fixture.index).unwrap();
    raw[60] ^= 1;
    fs::write(&fixture.index, &raw).unwrap();

    let store = open(&root);
    assert!(store.get_object(&fixture.commit).is_ok());
    let roots = vec![fixture.commit];
    let report = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
    assert_eq!(report.reachable, 10);
    assert!(report.missing_roots.is_empty());
    let mut removed = report.removed.clone();
    removed.sort();
    let mut expected = vec![fixture.packed_orphan, fixture.loose_orphan];
    expected.sort();
    assert_eq!(removed, expected);
    store.compact_packs(&CompactOptions::default()).unwrap();
    drop(store);

    let store = open(&root);
    for id in fixture.reachable() {
        assert!(store.get_object(&id).is_ok(), "{id} was collected");
    }
    assert!(store.verify_all().unwrap().is_clean());
}

/// A second write of a packed object makes a loose copy, and under the
/// default durability that copy is not synced until the next flush. A power
/// cut in between can leave its name with nothing sound behind it. The
/// packed copy was durable all along, and has to go on being read.
#[test]
fn a_loose_copy_cut_short_does_not_hide_the_packed_one() {
    let tree = ObjectEnvelope::new(
        ObjectKind::Tree,
        vec![ObjectId::compute(ObjectKind::Chunk, b"a dependency")],
        b"a tree page".to_vec(),
    )
    .unwrap();
    let objects: [(ObjectKind, Vec<u8>); 2] = [
        (ObjectKind::Chunk, b"durable and committed".to_vec()),
        (ObjectKind::Tree, tree.canonical_bytes()),
    ];
    type Torn<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;
    let torn: [(&str, Torn); 4] = [
        ("empty", &|_| Vec::new()),
        ("zeros", &|whole| vec![0u8; whole.len()]),
        ("half", &|whole| whole[..whole.len() / 2].to_vec()),
        ("body zeroed", &|whole| {
            let mut out = whole.to_vec();
            out[14..].fill(0);
            out
        }),
    ];
    for (kind, bytes) in &objects {
        for (what, tear) in torn {
            for then in ["store it again", "repack"] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path().join("objects");
                let store = FsObjectStore::open(&root).unwrap();
                let id = store.put_object(*kind, bytes).unwrap();
                let dependency = store
                    .put_object(ObjectKind::Chunk, b"a dependency")
                    .unwrap();
                store.flush().unwrap();
                store.repack(&RepackOptions::default()).unwrap();
                assert!(!loose_path(&store, &id).exists());

                // Stored again, not yet flushed; then the power goes.
                std::thread::sleep(Duration::from_millis(20));
                store.put_object(*kind, bytes).unwrap();
                let loose = loose_path(&store, &id);
                let whole = fs::read(&loose).unwrap();
                fs::write(&loose, tear(&whole)).unwrap();
                drop(store);

                let store = FsObjectStore::open(&root).unwrap();
                let context = format!("{kind:?}, {what}, {then}");
                assert_eq!(&store.get_object(&id).unwrap().bytes, bytes, "{context}");
                assert!(store.has_object(&id).unwrap(), "{context}");
                assert!(store.verify_object(&id).is_ok(), "{context}");
                let node = store.lookup(&id).unwrap().expect(&context);
                assert_eq!(node.stored_len, bytes.len() as u64, "{context}");
                assert!(store.verify_all().unwrap().is_clean(), "{context}");
                let roots = vec![id, dependency];
                let report = collect(&store, &|| Ok(roots.clone()), &no_grace()).unwrap();
                assert!(report.removed.is_empty(), "{context}");
                assert!(report.missing_roots.is_empty(), "{context}");

                if then == "store it again" {
                    // A file of the wrong length is not the object, and
                    // storing the object writes it. One of the right length
                    // is not read to find out; the pack goes on answering.
                    let torn = fs::read(&loose).unwrap();
                    store.put_object(*kind, bytes).unwrap();
                    let expected = if torn.len() == whole.len() {
                        &torn
                    } else {
                        &whole
                    };
                    assert_eq!(&fs::read(&loose).unwrap(), expected, "{context}");
                } else {
                    let report = store.repack(&RepackOptions::default()).unwrap();
                    assert!(report.skipped.is_empty(), "{context}: {:?}", report.skipped);
                    assert_eq!(report.damaged_removed, 1, "{context}");
                    assert!(!loose.exists(), "{context}");
                }
                assert_eq!(&store.get_object(&id).unwrap().bytes, bytes, "{context}");
                assert!(store.verify_all().unwrap().is_clean(), "{context}");
                let again = store.repack(&RepackOptions::default()).unwrap();
                assert!(again.skipped.is_empty(), "{context}");
                assert!(loose_files(&store).is_empty(), "{context}");
                assert_eq!(&store.get_object(&id).unwrap().bytes, bytes, "{context}");
            }
        }
    }
}

/// A file of the right length is taken for the object when the object is
/// stored again, and only has its timestamp brought forward. If its bytes
/// are wrong and a pack holds the object, that timestamp is the one record
/// that the object is wanted again. Whatever clears the file away — a repack,
/// an unpack — has to keep the date, or the object goes back to looking as
/// old as its pack and the next collection takes it.
#[test]
fn clearing_away_a_damaged_loose_copy_keeps_the_date_it_was_stored_again() {
    for length in ["the right length", "one byte short"] {
        for cleared_by in ["a repack", "an unpack"] {
            let context = format!("{length}, cleared by {cleared_by}");
            let dir = tempfile::tempdir().unwrap();
            let store = open(&dir.path().join("objects"));
            let bytes = vec![9u8; 3000];
            let id = store.put_object(ObjectKind::Chunk, &bytes).unwrap();
            let loose = loose_path(&store, &id);
            let whole = fs::read(&loose).unwrap();
            backdate(&loose, Duration::from_secs(3 * 3600));
            store.repack(&RepackOptions::default()).unwrap();
            assert!(!loose.exists());

            // The power went during a second write of it, some time ago.
            let left = if length == "the right length" {
                whole.len()
            } else {
                whole.len() - 1
            };
            fs::write(&loose, vec![0u8; left]).unwrap();
            backdate(&loose, Duration::from_secs(600));
            // Now someone stores it again, about to refer to it.
            store.put_object(ObjectKind::Chunk, &bytes).unwrap();

            if cleared_by == "a repack" {
                let report = store.repack(&RepackOptions::default()).unwrap();
                assert!(report.skipped.is_empty(), "{context}: {:?}", report.skipped);
                assert_eq!(report.objects_repacked, 1, "{context}");
                assert_eq!(
                    report.damaged_removed,
                    u64::from(left == whole.len()),
                    "{context}"
                );
                assert!(!loose.exists(), "{context}");
            } else {
                let report = store.unpack(&UnpackOptions::default()).unwrap();
                assert!(report.damaged.is_empty(), "{context}");
                assert_eq!(fs::read(&loose).unwrap(), whole, "{context}");
            }
            let age = store
                .object_written_at(&id)
                .unwrap()
                .unwrap()
                .elapsed()
                .unwrap();
            assert!(age < Duration::from_secs(60), "{context}: {age:?} old");
            let an_hour = GcOptions::default().with_grace(Duration::from_secs(3600));
            let report = collect(&store, &|| Ok(Vec::new()), &an_hour).unwrap();
            assert!(report.removed.is_empty(), "{context}");
            assert_eq!(report.kept_by_grace, 1, "{context}");
            assert_eq!(store.get_object(&id).unwrap().bytes, bytes, "{context}");
        }
    }
}

/// The same torn file with no pack behind it. A write cut short leaves a
/// file that is empty or stops part way, and storing the object again has to
/// store it, not answer that a file of that name exists.
#[test]
fn storing_an_object_again_replaces_a_loose_file_of_the_wrong_length() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    let bytes = b"written once, lost, and written again";
    let id = store.put_object(ObjectKind::Chunk, bytes).unwrap();
    let loose = loose_path(&store, &id);
    let whole = fs::read(&loose).unwrap();

    let mut longer = whole.clone();
    longer.push(0);
    for torn in [
        Vec::new(),
        whole[..14].to_vec(),
        whole[..whole.len() / 2].to_vec(),
        whole[..whole.len() - 1].to_vec(),
        longer,
    ] {
        fs::write(&loose, &torn).unwrap();
        assert!(store.get_object(&id).is_err());
        assert_eq!(store.put_object(ObjectKind::Chunk, bytes).unwrap(), id);
        assert_eq!(fs::read(&loose).unwrap(), whole);
        assert_eq!(store.get_object(&id).unwrap().bytes, bytes);
    }

    // A file of the right length is taken for the object without being
    // read: storing an object twice is one `stat`, not a read of the object.
    // What is wrong inside such a file is for a read to refuse and for
    // `verify_all` to report, and both do.
    let mut flipped = whole.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 0x01;
    fs::write(&loose, &flipped).unwrap();
    assert_eq!(store.put_object(ObjectKind::Chunk, bytes).unwrap(), id);
    assert_eq!(fs::read(&loose).unwrap(), flipped);
    assert!(store.get_object(&id).is_err());
    assert_eq!(store.verify_all().unwrap().failures.len(), 1);
    fs::write(&loose, &whole).unwrap();
    assert!(store.verify_all().unwrap().is_clean());
}

/// Storing an object that is already there says it is in use, and a
/// collection reads that off the file's timestamp. Said once it is said: the
/// timestamp is brought forward when it is old, and left alone when it is
/// recent, so a store that sees the same objects over and over is not
/// writing metadata every time.
#[test]
fn storing_an_object_again_brings_only_an_old_timestamp_forward() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    let bytes = b"stored, and stored, and stored";
    let id = store.put_object(ObjectKind::Chunk, bytes).unwrap();
    let loose = loose_path(&store, &id);
    let written = |path: &Path| fs::metadata(path).unwrap().modified().unwrap();

    backdate(&loose, Duration::from_secs(20));
    let recent = written(&loose);
    for _ in 0..3 {
        store.put_object(ObjectKind::Chunk, bytes).unwrap();
    }
    assert_eq!(written(&loose), recent, "a recent timestamp was rewritten");

    backdate(&loose, Duration::from_secs(3600));
    store.put_object(ObjectKind::Chunk, bytes).unwrap();
    let age = written(&loose).elapsed().unwrap();
    assert!(
        age < Duration::from_secs(30),
        "not brought forward: {age:?}"
    );

    // What the timestamp leaves unsaid, a collection allows for: an object
    // stored again inside the grace period is kept, though its file looks
    // older than the grace period is long.
    backdate(&loose, Duration::from_secs(40));
    store.put_object(ObjectKind::Chunk, bytes).unwrap();
    assert!(written(&loose).elapsed().unwrap() >= Duration::from_secs(40));
    let grace = GcOptions::default().with_grace(Duration::from_secs(10));
    let report = collect(&store, &|| Ok(Vec::new()), &grace).unwrap();
    assert!(report.removed.is_empty());
    assert_eq!(report.kept_by_grace, 1);
    // And no further than that.
    backdate(&loose, Duration::from_secs(75));
    let report = collect(&store, &|| Ok(Vec::new()), &grace).unwrap();
    assert_eq!(report.removed, vec![id]);
}

/// A pack whose index was lost, by something other than this code, holding
/// the only copy of an object written long ago. It is not a leftover: the
/// object is read, the pack stays, and a repack gives it its index back.
#[test]
fn a_pack_that_lost_its_index_keeps_its_objects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let id = store.put_object(ObjectKind::Chunk, b"only copy").unwrap();
    backdate(&loose_path(&store, &id), Duration::from_secs(2 * 3600));
    store.repack(&RepackOptions::default()).unwrap();
    let index = pack_files(&store, "idx").pop().unwrap();
    let pack = pack_files(&store, "pack").pop().unwrap();
    let written = fs::read(&index).unwrap();
    drop(store);
    fs::remove_file(&index).unwrap();

    let store = open(&root);
    assert_eq!(store.get_object(&id).unwrap().bytes, b"only copy");
    store
        .put_object(ObjectKind::Chunk, b"something else")
        .unwrap();
    // Every way of asking for old files to be cleared.
    let report = store
        .repack(&RepackOptions::default().with_leftover_grace(Duration::ZERO))
        .unwrap();
    assert_eq!((report.leftovers_removed, report.indexes_rebuilt), (0, 1));
    let report = store
        .compact_packs(&CompactOptions::default().with_leftover_grace(Duration::ZERO))
        .unwrap();
    assert_eq!(report.leftovers_removed, 0);
    assert!(pack.exists(), "the pack was deleted for want of an index");
    assert_eq!(fs::read(&index).unwrap(), written);
    for store in [&store, &open(&root)] {
        assert_eq!(store.get_object(&id).unwrap().bytes, b"only copy");
        assert_eq!(store.object_count().unwrap(), 2);
    }
}

/// The first build of the store wrote `info` and never read it. Whatever a
/// crash, a disk or a person left in it, that build went on opening the
/// store — so this one does, and reads the packs it finds whatever the file
/// says.
#[test]
fn a_store_opens_whatever_its_info_file_was_left_holding() {
    let contents: [&[u8]; 8] = [
        b"\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        b"cavs-object-store 1\n",
        b"",
        b"cavs-object-store",
        b"garbage\n",
        b"cavs-object-store 1 \n# note\n",
        b"\xff\xfe not text",
        b"cavs-object-store 0\n",
    ];
    for content in contents {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        fs::create_dir_all(root.join("loose")).unwrap();
        fs::write(root.join("info"), content).unwrap();
        let context = String::from_utf8_lossy(content).into_owned();
        let store =
            FsObjectStore::open(&root).unwrap_or_else(|e| panic!("{context:?} did not open: {e}"));
        assert_eq!(store.format(), STORE_FORMAT_V1, "{context:?}");
        let id = store.put_object(ObjectKind::Chunk, b"as ever").unwrap();
        assert_eq!(store.get_object(&id).unwrap().bytes, b"as ever");
        assert_eq!(fs::read(root.join("info")).unwrap(), content);
    }

    // A packed store whose `info` was overwritten is still a packed store.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let packed = store.put_object(ObjectKind::Chunk, b"in a pack").unwrap();
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(store.format(), STORE_FORMAT_V2);
    drop(store);
    for content in contents {
        fs::write(root.join("info"), content).unwrap();
        let store = open(&root);
        assert_eq!(store.get_object(&packed).unwrap().bytes, b"in a pack");
        assert_eq!(store.pack_stats().unwrap().packs, 1);
    }
    // And says so again as soon as it next writes a pack.
    let store = open(&root);
    store.put_object(ObjectKind::Chunk, b"one more").unwrap();
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("info")).unwrap(),
        "cavs-object-store 2\n"
    );
}

/// Read an object the way a build from before packs does: from its loose
/// file, and from nowhere else.
fn read_as_a_build_without_packs(root: &Path, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
    let hex = id.to_hex();
    let raw = fs::read(root.join("loose").join(&hex[..2]).join(&hex[2..])).ok()?;
    assert_eq!(&raw[..8], b"CAVSOBJ\x01");
    assert_eq!(u16::from_le_bytes([raw[8], raw[9]]), STORE_FORMAT_V1);
    let kind =
        ObjectKind::from_tag(u32::from_le_bytes([raw[10], raw[11], raw[12], raw[13]])).unwrap();
    let bytes = raw[14..].to_vec();
    assert_eq!(ObjectId::compute(kind, &bytes), *id);
    Some((kind, bytes))
}

/// The way back. A build from before packs reads only loose objects, so a
/// packed store has to be unpacked before such a build opens it — and after
/// an unpack there is nothing left in the store that build cannot see.
#[test]
fn unpacking_gives_back_a_store_a_build_without_packs_can_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let mut written: BTreeMap<ObjectId, (ObjectKind, Vec<u8>)> = BTreeMap::new();
    let mut put = |kind: ObjectKind, bytes: Vec<u8>| {
        let id = store.put_object(kind, &bytes).unwrap();
        written.insert(id, (kind, bytes));
        id
    };
    let mut commits = Vec::new();
    for generation in 0..4u32 {
        let chunks: Vec<ObjectId> = (0..12u32)
            .map(|i| {
                put(
                    ObjectKind::Chunk,
                    format!("generation {generation} chunk {i}")
                        .repeat(1 + i as usize)
                        .into_bytes(),
                )
            })
            .collect();
        let tree = ObjectEnvelope::new(ObjectKind::Tree, chunks, vec![generation as u8]).unwrap();
        let tree = put(ObjectKind::Tree, tree.canonical_bytes());
        let commit =
            ObjectEnvelope::new(ObjectKind::Commit, vec![tree], vec![generation as u8]).unwrap();
        commits.push(put(ObjectKind::Commit, commit.canonical_bytes()));
        // Several packs, and small ones, so more than one has to go.
        store
            .repack(&RepackOptions::default().with_max_pack_bytes(700))
            .unwrap();
    }
    assert!(pack_files(&store, "pack").len() > 4);
    assert_eq!(store.format(), STORE_FORMAT_V2);
    for path in pack_files(&store, "pack") {
        backdate(&path, Duration::from_secs(3 * 24 * 3600));
    }

    // Some removed, which must stay removed; one stored again, which has a
    // loose copy already; one never packed.
    let removed: Vec<ObjectId> = written.keys().copied().step_by(7).collect();
    for id in &removed {
        assert!(store.remove_object(id).unwrap());
        written.remove(id);
    }
    let (again, (kind, bytes)) = written
        .iter()
        .nth(5)
        .map(|(id, o)| (*id, o.clone()))
        .unwrap();
    store.put_object(kind, &bytes).unwrap();
    let never_packed = store
        .put_object(ObjectKind::Chunk, b"never packed")
        .unwrap();
    written.insert(never_packed, (ObjectKind::Chunk, b"never packed".to_vec()));
    assert!(written
        .keys()
        .any(|id| read_as_a_build_without_packs(&root, id).is_none()));

    let packs = pack_files(&store, "pack");
    let rehearsal = store.unpack(&UnpackOptions::dry_run()).unwrap();
    assert!(rehearsal.dry_run);
    assert_eq!(rehearsal.objects_unpacked as usize, written.len() - 2);
    assert_eq!(rehearsal.objects_already_loose, 1);
    assert_eq!(rehearsal.packs_removed as usize, packs.len());
    assert_eq!(pack_files(&store, "pack"), packs);
    assert_eq!(loose_files(&store).len(), 2);
    assert_eq!(store.format(), STORE_FORMAT_V2);

    let report = store.unpack(&UnpackOptions::default()).unwrap();
    assert_eq!(
        (
            report.objects_unpacked,
            report.objects_already_loose,
            report.packs_removed,
            report.bytes_unpacked
        ),
        (
            rehearsal.objects_unpacked,
            rehearsal.objects_already_loose,
            rehearsal.packs_removed,
            rehearsal.bytes_unpacked
        )
    );
    assert!(report.damaged.is_empty());
    assert_eq!(report.format, STORE_FORMAT_V1);
    // The directory stays, with nothing in it: a build from before packs
    // never looks there, and a handle that knew the store without one must
    // not find it looking the same again.
    assert!(fs::read_dir(root.join("packs")).unwrap().next().is_none());
    assert_eq!(
        fs::read_to_string(root.join("info")).unwrap(),
        "cavs-object-store 1\n"
    );
    assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);

    // Everything, and nothing else, as loose files.
    assert_eq!(loose_files(&store).len(), written.len());
    for (id, object) in &written {
        assert_eq!(
            read_as_a_build_without_packs(&root, id).as_ref(),
            Some(object),
            "{id}"
        );
    }
    for id in &removed {
        assert!(read_as_a_build_without_packs(&root, id).is_none());
    }
    // An object unpacked is as old as its pack was; one stored since is not.
    let age = |id: &ObjectId| {
        fs::metadata(loose_path(&store, id))
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap()
    };
    assert!(age(&again) < Duration::from_secs(3600));
    assert!(age(&never_packed) < Duration::from_secs(3600));
    let unpacked = written
        .keys()
        .find(|id| **id != again && **id != never_packed);
    assert!(age(unpacked.unwrap()) > Duration::from_secs(2 * 24 * 3600));

    for store in [&store, &open(&root)] {
        assert_eq!(store.format(), STORE_FORMAT_V1);
        assert_eq!(
            store.list_objects().unwrap(),
            written.keys().copied().collect::<Vec<_>>()
        );
        for (id, (kind, bytes)) in &written {
            let object = store.get_object(id).unwrap();
            assert_eq!((&object.kind, &object.bytes), (kind, bytes));
        }
        assert!(store.verify_all().unwrap().is_clean());
        assert_eq!(store.pack_stats().unwrap().packs, 0);
    }
    // Unpacking what has no packs is nothing.
    let nothing = store.unpack(&UnpackOptions::default()).unwrap();
    assert_eq!((nothing.objects_unpacked, nothing.packs_removed), (0, 0));

    // And forwards again, when the newer build is back.
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(store.format(), STORE_FORMAT_V2);
    assert!(loose_files(&store).is_empty());
    for (id, (_, bytes)) in &written {
        assert_eq!(&store.get_object(id).unwrap().bytes, bytes);
    }
}

/// An unpack does not delete a pack it could not get every object out of,
/// and a store that still has a pack still says so.
#[test]
fn an_unpack_leaves_a_pack_it_cannot_read_every_object_of() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("objects");
    let store = open(&root);
    let payloads: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i ^ 0x5a; 400]).collect();
    let ids: Vec<ObjectId> = payloads
        .iter()
        .map(|bytes| store.put_object(ObjectKind::Chunk, bytes).unwrap())
        .collect();
    store.repack(&RepackOptions::default()).unwrap();
    let other = store
        .put_object(ObjectKind::Chunk, b"in a second pack")
        .unwrap();
    store.repack(&RepackOptions::default()).unwrap();
    assert_eq!(pack_files(&store, "pack").len(), 2);
    drop(store);

    // One byte inside one object of the larger pack.
    let pack = pack_files(&open(&root), "pack")
        .into_iter()
        .max_by_key(|path| fs::metadata(path).unwrap().len())
        .unwrap();
    let mut raw = fs::read(&pack).unwrap();
    let victim = 3;
    let at = raw
        .windows(payloads[victim].len())
        .position(|window| window == payloads[victim])
        .unwrap();
    raw[at + 100] ^= 0x04;
    fs::write(&pack, &raw).unwrap();

    let store = open(&root);
    let report = store.unpack(&UnpackOptions::default()).unwrap();
    assert_eq!(report.damaged.len(), 1);
    assert_eq!(report.damaged[0].0, ids[victim]);
    assert_eq!(report.packs_removed, 1);
    assert_eq!(report.format, STORE_FORMAT_V2);
    assert_eq!(pack_files(&store, "pack"), vec![pack]);
    assert_eq!(open(&root).format(), STORE_FORMAT_V2);
    for (index, id) in ids.iter().enumerate() {
        if index == victim {
            assert!(store.get_object(id).is_err());
        } else {
            assert!(read_as_a_build_without_packs(&root, id).is_some());
        }
    }
    assert!(read_as_a_build_without_packs(&root, &other).is_some());
}

/// A collection judges an object stored again by its fresh timestamp and
/// keeps it. While it judges, the object has to stay readable: a read made
/// straight after a successful write must find what was written.
#[test]
fn an_object_just_stored_is_never_missing_while_a_collection_sweeps() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("objects"));
    let bodies: Vec<Vec<u8>> = (0..600u32)
        .map(|i| format!("object {i}").into_bytes())
        .collect();
    for body in &bodies {
        store.put_object(ObjectKind::Chunk, body).unwrap();
    }
    let stop = AtomicBool::new(false);
    let puts = AtomicU64::new(0);
    let vanished = AtomicU64::new(0);
    let failed = AtomicU64::new(0);
    let sweeps = AtomicU64::new(0);

    std::thread::scope(|scope| {
        for writer in 0..4u64 {
            let (store, bodies) = (&store, &bodies);
            let (stop, puts, vanished, failed) = (&stop, &puts, &vanished, &failed);
            scope.spawn(move || {
                let mut state = 0x9e37_79b9_7f4a_7c15u64.wrapping_mul(writer + 1);
                while !stop.load(Ordering::Relaxed) {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    let body = &bodies[(state % bodies.len() as u64) as usize];
                    let id = store.put_object(ObjectKind::Chunk, body).unwrap();
                    let stored = Instant::now();
                    let read = store.get_object(&id);
                    let took = stored.elapsed();
                    puts.fetch_add(1, Ordering::Relaxed);
                    match read {
                        Ok(_) => {}
                        // Within the grace period of the write, so no honest
                        // removal explains it.
                        Err(ObjectError::NotFound(_)) if took < Duration::from_millis(5) => {
                            vanished.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(ObjectError::NotFound(_)) => {}
                        Err(_) => {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            });
        }
        let (store, stop, sweeps) = (&store, &stop, &sweeps);
        scope.spawn(move || {
            let options = GcOptions::default().with_grace(Duration::from_millis(50));
            while !stop.load(Ordering::Relaxed) {
                collect(store, &|| Ok(Vec::new()), &options).unwrap();
                sweeps.fetch_add(1, Ordering::Relaxed);
            }
        });
        std::thread::sleep(Duration::from_secs(3));
        stop.store(true, Ordering::Relaxed);
    });

    assert!(sweeps.load(Ordering::Relaxed) > 0);
    assert!(puts.load(Ordering::Relaxed) > 1000);
    assert_eq!(failed.load(Ordering::Relaxed), 0);
    assert_eq!(
        vanished.load(Ordering::Relaxed),
        0,
        "of {} writes",
        puts.load(Ordering::Relaxed)
    );
    assert_eq!(fs::read_dir(store.root().join("tmp")).unwrap().count(), 0);
}
