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
claim on. The next repack packs it again and buries the older one. Compaction
keeps the ages it found, so compacting often does not keep garbage alive.

**A loose copy that does not read does not hide a packed one.** A second write
of a packed object is not synced until the next `flush`, and a power cut in
between can leave its file empty under the right name. Reads fall through to
the pack; storing the object again checks the file against the bytes in hand
and rewrites it; a repack deletes it.

**A crash leaves nothing to repair.** A pack is written under `tmp/`, synced,
renamed, and only then indexed. A crash in between leaves a pack without an
index, which is read like any other, beside the files it was about to replace.

Run one repack, compaction, unpack or collection at a time on a store. A
handle serialises its own, and keeps them apart from its own writers; nothing
serialises two processes.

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
the packs, and — once no pack is left — sets `info` back to format 1. What was
removed stays removed. A pack holding an object that does not read back is
left in place and listed in `UnpackReport::damaged`, and the store stays at
format 2 until it is dealt with: check `report.format` before pointing an
older version at the store.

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
