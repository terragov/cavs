# cavs-object

Content-addressed structural objects for CAVS.

CAVS-1 stores chunks of payload. This generalises that into an object graph:
alongside chunks, a store holds small immutable objects — trees, commits,
indexes, whatever a consumer defines — each naming the objects it depends on.

The split of responsibility is deliberate. CAVS knows ids, dependencies,
reachability and transfer. It does not know what a commit means; that belongs
to the layer above, which stores its schema in the opaque body of an object.

## What is here

| Module | What it does |
| --- | --- |
| `id` | Object classes and domain-separated identity |
| `envelope` | The canonical wire form, and a decoder that rejects every other |
| `store` | A directory of objects, atomic and self-describing |
| `pack` | Many objects in one file, for a store too large to keep loose |
| `walk` | Reachability, budgeted against a hostile graph |
| `negotiate` | Capabilities, and have-sets exact or probabilistic |
| `bundle` | A verifiable subgraph in one file |
| `sign` | Ed25519 over roots and bundles |
| `promise` | Objects that are absent on purpose |
| `gc` | Deleting what nothing can reach, and nothing else |

## Identity

```text
structural: blake3("cavs-object-v1" ‖ kind ‖ canonical_bytes)
chunk:      blake3(payload)
```

Chunks are the deliberate exception. Their id is exactly what CAVS-1 already
writes, so every manifest and packfile in an existing store keeps naming the
same bytes. Everything else is domain-separated by class, so the same bytes
filed under two classes are two different objects and a decoder cannot be
steered into reading a tree as a commit.

## Three properties worth knowing

**A walk never opens a body.** A chunk has no dependencies by construction, so
the store answers a payload lookup from its 14-byte header and the file size.
Walking 64 MiB of payload measures 5.3 ms against 48.6 ms to read it — and that
is warm cache, where the gap is at its narrowest.

**Durability is batched.** An object is named by its own hash, so a torn write
is detectable and recoverable. What must be ordered is not each object against
a power cut but every object against the reference that names it: write,
`flush`, then publish. Per-object fsync made a handful of small writes take
26 ms; batched, 0.96 ms.

**Absence has three meanings.** Here, promised, or missing — and only the last
is a problem. Without that distinction a metadata-only clone is indistinguishable
from a damaged store.

## Packs

An object is always written as its own file, `loose/<2 hex>/<rest>`. That is
the right shape for writing — one atomic rename, no shared state — and the
wrong one for keeping millions of small objects, which cost an inode each and
are slow to copy. So a store can be repacked:

```rust
let report = store.repack(&RepackOptions::default().with_min_age(Duration::from_secs(3600)))?;
let report = store.compact_packs(&CompactOptions::default())?;
let stats = store.pack_stats()?;
```

> **Before you repack a store, read [Upgrading, and going back](#upgrading-and-going-back).**
> A store that has been repacked must never be opened by a version of this
> crate from before packs. Nothing packs a store unless you call `repack`.

`repack` moves loose objects into `packs/pack-<name>.pack`, each with a
`pack-<name>.idx` beside it, and deletes a loose file only once the pack and
its index are synced and published — synced whatever the store's
`Durability`, because the files it deletes may have been durable. Nothing
else about the store changes: writes still land loose, and every read —
`get_object`, `has_object`, a walk, a bundle, a collection — looks at the
loose file first and the packs second, and verifies what it reads against the
id either way. A handle that was open before another one repacked or
compacted finds the new packs on its next miss, for the price of one `stat`.

**An object that is moving is never reported missing.** A repack takes an
object from a loose file into a pack and an unpack takes it back, and a read
that looked for the loose file before such a move and at the packs after it
would find the object in neither. So a read only answers "not here" when the
packs it asked were already the handle's own before it looked for the loose
file and are still what the directory holds afterwards; otherwise it looks in
both places again. That holds through the handle doing the moving and through
any other handle on the same directory.

**The index is never trusted, and never needed.** It carries the pack's
checksum and its own, and one that is cut short, edited, belongs to another
pack or is missing is set aside. A pack says of itself everything its index
says, so the index is worked out again from the pack: in memory by the handle
that found it wanting (`PackStats::packs_without_index`), and back on disk by
the next repack or compaction. A pack file is never deleted as a leftover,
with an index or without.

**A pack that cannot be read is an error, not an absence.** If a pack will not
open, or fails its own checksum with no index to open it by, or its tombstones
cannot be read, the store does not know what it holds. While that lasts:

- an object the store does not find is `ObjectError::UnreadablePack`, naming
  the pack — never `NotFound`, and `has_object` does not answer `false`;
- `list_objects` and `object_count` return the same error, because a list
  with that pack's objects left out would look complete;
- `collect`, `repack`, `compact_packs`, `unpack` and `remove_object` return
  the same error and delete nothing. A collection that took such a pack for
  empty would delete everything a commit inside it was keeping alive;
- writes go on as before, and so do reads of what the other packs and the
  loose files hold;
- the pack is tried again at every lookup that might have needed it, so a
  cause that passes — too many open files, a permission — passes for the
  store too. (One verdict is kept for a few seconds: a pack found damaged by
  reading all of it is not read through again until its files change.)
  `PackStats::ignored_packs` and `StoreVerifyReport::ignored_packs` say which
  pack and why.

**Removal is a tombstone.** `remove_object` and a collection cannot cut an
object out of the middle of a pack, so they append its id to
`pack-<name>.del`, each record checksummed on its own so a torn append loses
one removal and no more. The object is gone from every read at once; its bytes
stay until `compact_packs` rewrites the pack without them. By default a pack is
rewritten once 30% of it is dead, and `folding_packs_under` merges the small
packs that frequent repacking leaves behind.

**A pack is as old as the youngest object in it.** A collection tells garbage
from a transaction in flight by when an object was last stored, so storing an
object again brings its timestamp forward — and writes a loose copy if the only
one was packed. That copy is not only a timestamp: a pack is something a
collection in another process may be removing the object from at that moment,
and a loose file the write made itself is the one copy nothing else has a
claim on. The next repack packs it again and buries the older one; if the
pack that comes out is the very one the object was in, it is published over
the old one under a younger timestamp, and a handle that had the old file open
notices the file under the name is another and reads the age of that one.
Compaction keeps the ages it found, so compacting often does not keep garbage
alive.

**Storing an object that is already there costs one `stat`.** A loose file is
a 14-byte header and the object's bytes, so the length it must have is known
from the bytes in hand. A file of that length is taken for the object, and
its timestamp is brought forward only when it is more than a minute old — a
store that is handed the same objects again and again is not writing metadata
each time. To make up for that minute, `collect` takes any grace period other
than zero a minute longer than it says; a grace of zero is not extended, and
protects nothing stored again during the sweep. A file of another length is
what a write cut short by a crash leaves — empty, or stopped part way — and is
written afresh. A file of the right length with the wrong bytes in it is not
looked for by `put_object`: a read refuses it, and `verify_all` reports it.

**A loose copy that does not read does not hide a packed one.** A second write
of a packed object is not synced until the next `flush`, and a power cut in
between can leave its file damaged under the right name. Reads fall through to
the pack. A repack deletes the file and keeps its date: the file may have been
taken for the object by a later `put_object` and had its timestamp brought
forward, which is then the only record that the object is wanted again, so
the object is packed again from the sound copy under the file's timestamp.
An unpack does the same with the loose file it writes.

**A crash leaves nothing to repair.** A pack is written under `tmp/`, synced,
renamed, and only then indexed. A crash in between leaves a pack without an
index, which is read like any other, beside the files it was about to replace.
A repack that finds its objects already in a pack — placed by a run that died,
or that could not sync the directory — syncs that pack, its index and the
directory itself before it deletes a loose file in favour of it.

**One maintainer at a time.** A repack, a compaction, an unpack, a collection
and `remove_object` each copy objects from one place to another and delete the
place they were, and none of them is safe against another doing the same.

- Within one `FsObjectStore` this is enforced: each takes the handle's
  maintenance lock and holds it to the end. A collection holds it from before
  it marks until after it sweeps, so `remove_object` — and anything else on
  the list — called through the same handle waits for a running collection or
  repack to finish, however long that is. The function that reads a
  collection's roots is called with the lock held and must not call any of
  them.
- Between two handles, or two processes, nothing enforces it, and it is the
  business of whatever already keeps two writers off the same references.
  A collection does notice that the packs were rearranged under its mark,
  deletes nothing, and sets `GcReport::aborted_because_packs_changed`.
- Reading objects needs no such care, from any handle, at any time —
  including while another handle repacks, compacts or unpacks. Neither does
  storing them, with one exception.
- The exception: storing an object again through one handle while a
  collection through another handle, or in another process, is sweeping
  that same object. If the object is old and nothing refers to it, the
  second write is the only sign that it is wanted, and all it does is bring
  the file's timestamp forward. The collection reads the timestamp and then
  deletes the file, and a write that lands between those two steps is lost:
  `put_object` returns the id, and the file is gone. Through one handle the
  two are under the same lock and this cannot happen. So the writers of a
  store and its collection belong on the same handle, or the references
  that will name the objects have to be published — and the collection has
  to see them as roots — before it runs.

A compaction and an unpack wait a moment — a tenth of a second, or three
seconds on a filesystem that stamps directories in whole seconds — before they
delete a pack, so that a pack is never created and deleted inside one tick of
the directory's clock, which a reader on another handle could not tell from
nothing having happened.

### Upgrading, and going back

The `info` file of a store says `cavs-object-store 1` until its first pack is
written and `cavs-object-store 2` from then on (`FsObjectStore::format`,
`STORE_FORMAT_V2`). This version refuses a number it does not know with
`ObjectError::UnsupportedFormat` instead of guessing.

**A store that has been repacked needs this version of the crate or newer, in
every program that opens it.** Versions from before packs cannot be taught to
refuse: they never read `info`. Pointed at a packed store, one of them

- reports every packed object as not found, and
- if it runs a collection, deletes the loose objects that were reachable only
  through packed ones.

So the order is: upgrade every program that opens the store, and only then
call `repack` for the first time. Upgrading alone changes nothing on disk — a
store that is never repacked stays at format 1, readable by both.

To go back, unpack first:

```rust
let report = store.unpack(&UnpackOptions::default())?;
assert_eq!(report.format, STORE_FORMAT_V1);
```

`unpack` writes every packed object out as a loose file, syncs them, deletes
the packs, and — once no pack is left — sets `info` back to format 1. The
`packs` directory stays, empty. What was removed stays removed. A pack holding
an object that does not read back is left in place and listed in
`UnpackReport::damaged`, and the store stays at format 2 until it is dealt
with: check `report.format` before pointing an older version at the store.

While a store is being unpacked, other handles and other processes on it:

- may read and store objects, as at any other time;
- must not run `collect`, `repack`, `compact_packs`, `unpack` or
  `remove_object` — the rule above, and the reason it matters most here: a
  repack that runs into an unpack puts objects back into packs the unpack is
  about to report gone;
- must not be a version from before packs. Point one at the store only after
  `unpack` has returned with `report.format == 1`.

`FsObjectStore::format` is what `info` said when that handle last read it — on
opening, and each time it publishes a pack or unpacks. A handle decides
whether to raise the format from the file, not from what it remembers, so a
store another handle unpacked is raised again by the next repack through any
handle.

## Bundles

```bash
cavs bundle create --root <object-id> --out repo.cavsbundle
cavs bundle inspect repo.cavsbundle
cavs bundle verify repo.cavsbundle
cavs bundle import ./store repo.cavsbundle
```

Nothing is published until all of it verifies: the footer, then the table, then
every object against the id it is filed under, and only then is anything
written. A truncated or edited bundle fails with the store byte-identical to
before. Importing twice is importing once.
