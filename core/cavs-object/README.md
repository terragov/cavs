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

`repack` moves loose objects into `packs/pack-<name>.pack`, each with a
`pack-<name>.idx` beside it, and deletes a loose file only once the pack and
its index are durable and published. Nothing else about the store changes:
writes still land loose, and every read — `get_object`, `has_object`, a walk, a
bundle, a collection — looks at the loose file first and the packs second, and
verifies what it reads against the id either way. A handle that was open before
another one repacked or compacted finds the new packs on its next miss, for the
price of one `stat`.

**The index is never trusted.** It carries the pack's checksum and its own. One
that is cut short, edited, or belongs to another pack is ignored and reported
(`PackStats::ignored_packs`, `StoreVerifyReport::ignored_packs`), never read
around; the pack it was for is left where it is.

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
one was packed, because a pack's timestamp is shared by everything in it. The
next repack packs that copy again and buries the older one. Compaction keeps
the ages it found, so compacting often does not keep garbage alive.

**A crash leaves nothing to repair.** A pack is written under `tmp/`, synced,
renamed, and only then indexed; a pack without an index is invisible, and the
next repack or compaction deletes what an interrupted one left, once it is
older than `leftover_grace`.

Run one repack, compaction or collection at a time on a store. A handle
serialises its own; nothing serialises two processes.

### Store format 2

The `info` file of a store says `cavs-object-store 1` until its first pack is
written and `cavs-object-store 2` from then on (`FsObjectStore::format`,
`STORE_FORMAT_V2`). **A store that has been repacked needs this version of the
crate or newer.** An older build does not look at `info` and would read a
packed store as missing every packed object; this one refuses a version it
does not know with `ObjectError::UnsupportedFormat` instead of guessing. A
store that is never repacked stays at version 1 and readable by both.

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
