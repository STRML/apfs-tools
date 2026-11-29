# Design prompt: remove one file from APFS Time Machine snapshots in place

You are designing and building `apfs-snapshot-prune`, an offline tool that deletes every version of one file (and later, folders) from existing snapshots of an APFS Time Machine backup volume. It edits the volume's on-disk structures directly because macOS provides no way to do this: APFS snapshots are read-only, the kernel mounts them read-only, and `tmutil delete -p` works only on the legacy HFS backup format.

Read [FEASIBILITY.md](FEASIBILITY.md) first for the technical risk analysis, scope split, and go/no-go gates.

Your first two deliverables:

1. Phase 0 feasibility spike: verify the encryption layer on the target image (read-only), and prove on a ~100 MiB disposable macOS APFS snapshot image that a minimal retroactive snapshot edit passes `fsck_apfs -n` and survives `diskutil apfs deleteSnapshot`.
2. Design document (`docs/design.md`): a complete specification a reviewer can approve before any production code writes to a disk. Build the writer only after Phase 0 passes and `docs/design.md` is approved.

## The motivating case

```text
NAS (Synology, btrfs)  --SMB-->  Workstation.sparsebundle  (encrypted AES-256, 64 MiB bands, 16 TB logical)
                                    `-- APFS container --> volume "Backups of Workstation"  (6.0 TB used)
                                          `-- 64 snapshots  com.apple.TimeMachine.<YYYY-MM-DD-HHMMSS>.backup
```

- One file, `/Users/<user>/Parallels/vm-data.hdd/vm-data.hdd.0.{<uuid>}.hds` (a Windows VM data disk), appears in 57 of the 64 backups as 31 distinct versions of 11.3 to 38.6 GiB. Time Machine stores each changed version as a full copy, so this one file holds 532.5 GiB of the volume.
- 19 of those versions exist in only one snapshot each (306.6 GiB). Deleting whole backups would free them, but it would also erase everything else in those backups. The goal is to keep the backup history and drop only this file.
- Measurement method: mount each snapshot read-only with `mount_apfs -o rdonly,nobrowse -s <snapshot> /dev/diskNs1 <dir>` (works without root) and record the file's mtime and size per snapshot. Reuse this as the before/after check.

## What a backup snapshot contains

```text
snapshot root
|-- <date>.backup/                   xattrs: com.apple.backup.SnapshotNumber, SnapshotVersion,
|   |-- .com.apple.timemachine.checkpoint    com.apple.backupd.SnapshotState, SnapshotStartDate,
|   |-- .special_paths.plist                 SnapshotCompletionDate, SnapshotTotalBytesCopied, SnapshotType
|   `-- Macintosh HD - Data/         xattrs: com.apple.backupd.SnapshotVolumeUUID, VolumeBytesUsed,
|                                            SnapshotVolumeFSEventStoreUUID, SnapshotVolumeLastFSEventID, ...
|-- backup_manifest.plist            per-backup stats, including "changed" and "propagated" byte counts
`-- com.apple.TimeMachine.inheritance.plist
```

`backup_manifest.plist` and snapshot xattrs record byte totals per backup. Test on a local Time Machine fixture what Time Machine does when those totals disagree with the data, and decide in `docs/design.md` whether to update them or leave them stale.

## V1 vs V2 scope

Keep V1 tight to limit on-disk blast radius:

| Scope | Included | Deferred |
|---|---|---|
| **V1** | Single regular file; full-lifetime removal across every snapshot holding each version; unencrypted APFS volume inside an encrypted sparsebundle | Recursive folders, arbitrary snapshot subsets (punching holes mid-chain), DECMPFS compressed files, APFS native encryption (VEK/`j_crypto_val_t`) |
| **V2** | Recursive directory pruning, partial snapshot subset removal, DECMPFS compression, APFS-encrypted volumes | - |

Confirm in Phase 0 whether the target volume is APFS-encrypted (`APFS_FS_UNENCRYPTED` unset in `diskutil apfs list`). `hdiutil attach -nomount` decrypts the sparsebundle layer only, not APFS native volume encryption.

## What has to change on disk

APFS keeps each snapshot as a metadata record (`j_snap_metadata_val_t`: `sblock_oid`, `extentref_tree_oid`, name, xid) pointing to a frozen copy of the volume superblock. The superblock reaches the filesystem tree through the object map (omap), whose entries are keyed by `(oid, xid)`. Filesystem tree nodes are copy-on-write, so unchanged nodes are shared across consecutive snapshots and the live volume. Confirm exact sharing behavior on real fixture images rather than assuming it.

Removing a file's versions across affected snapshots requires handling all of the following:

1. Snapshot and extent discovery: find every snapshot referencing the target path, its inode, its data stream (`j_dstream_id_val_t` / `private_id`, which can differ from `inode_id` for clones), its hard links (`j_sibling_val_t`, `j_sibling_map_val_t`), and its physical extents. Refuse or skip extents shared with any non-target inode.
2. Retroactive B-tree edits and `o_xid` invariants: snapshot `S_k` at transaction `x_k` resolves virtual OID `V` to the omap entry with the largest `ok_xid <= x_k`, and `fsck_apfs` checks `obj.o_xid == ok_xid <= x_k` along every path from `S_k`'s frozen superblock. Replacement snapshot nodes cannot carry the new live `nx_next_xid`, and mutating a shared OID at `x_k` alters later snapshots unless guarded. Design and verify the exact strategy (for example, allocating fresh virtual OIDs per affected snapshot with backdated `o_xid = x_k`, bubbling CoW copies up to each snapshot's frozen `apfs_root_tree_oid`, and updating each snapshot's frozen `sblock_oid` without disturbing untouched snapshots or the live volume).
3. Filesystem metadata checked by `fsck_apfs`:
   - Delete inode, directory entry, xattr, dstream, and file-extent records, rebalancing B-tree nodes on underflow.
   - Update parent directory `nchildren` and recursive `j_dir_stats_val_t` (`APFS_INODE_MAINTAIN_DIR_STATS`) on every ancestor directory up to the volume root.
   - Update per-snapshot frozen `apfs_superblock_t` counters (`apfs_fs_alloc_count`, `apfs_num_files`, `apfs_total_blocks_alloced`, `apfs_total_blocks_freed`) and check any `apfs_snap_meta_ext_obj_id` fields.
4. Delta `extentref_tree` chains: each snapshot's `extentref_tree_oid` is a delta tree (`NEW` allocations and `UPDATE` +/- refcount changes since the prior snapshot), not a flat global refcount table. If an extent was born in `S5`, survived through `S12`, and was deleted before `S13`, `S6..S12` hold no extentref entries for it, `S5` holds `+1`, and `S13` holds `-1`. Removing that version across its full lifetime requires canceling both the birth entry in `S5` and the matching negative delta in `S13` to prevent refcount underflow.
5. 16 TB Space Manager updates: return blocks whose refcount reaches 0 through `spaceman_phys_t`, updating bitmaps, Chunk Info Blocks (CIBs), Chunk Address Blocks (CABs) required on multi-terabyte containers, internal pool bitmaps (`sm_ip_bm`), and free queues (`spaceman_free_queue_t`).
6. Non-destructive CoW checkpoint commit and rollback: inspect `nx_reaper_oid` before editing and abort if an APFS reaper job is already in flight. Recompute Fletcher-64 checksums on every written object. Write all new blocks into free space without overwriting any block referenced by the prior checkpoint, flush, record a local undo journal of modified blocks, and commit the new `nx_superblock_t` checkpoint slot last.
7. Sparsebundle band reclamation: freeing blocks in APFS does not shrink the `.sparsebundle` on the NAS until `hdiutil compact` runs, and `hdiutil compact` only deletes whole 64 MiB bands that become 100% free. The read-only analyzer must estimate whole-band reclamation before any write.

The design must specify how each step works, which structures it reads and writes, and how APFS's own snapshot deletion (the container's reaper, which merges delta extentref trees into the following snapshot) performs the equivalent work.

## Sources to start from

| Source | Use |
|---|---|
| [Apple File System Reference (PDF)](https://developer.apple.com/support/apple-file-system/Apple-File-System-Reference.pdf) | Object map, snapshot tree, `omap_snapshot_t`, `j_phys_ext_val_t`, space manager, checkpoints, Fletcher-64 checksums (note: last updated 2020; confirm newer fields on live macOS images) |
| [linux-apfs/linux-apfs-rw](https://github.com/linux-apfs/linux-apfs-rw) | Only public APFS writer (experimental, "real risk of data corruption"); mounts snapshots read-only via `snap=` |
| [linux-apfs/apfsprogs](https://github.com/linux-apfs/apfsprogs) | Reference C implementation for `apfsck` snapshot/spaceman checks (Linux-only and lags newer macOS APFS flags; use as reference, not as the primary macOS validator) |
| [sgan81/apfs-fuse](https://github.com/sgan81/apfs-fuse) | Read-only APFS parser |
| Sleuth Kit `apfs_snap_metadata` docs; Eclectic Light articles on APFS snapshots and Time Machine on APFS | Snapshot metadata layout, reaper behavior, Time Machine backup structure |

No public code or paper edits data inside an APFS snapshot. Confirm every struct layout and invariant on real macOS images, not only from documentation.

## Constraints

- Never write to the original backup image. Every write targets a copy (for example, a btrfs reflink copy via `cp -a --reflink=always` on the NAS).
- Run offline against an attached, unmounted volume: `hdiutil attach -nomount` decrypts the sparsebundle layer and exposes `/dev/rdiskN`. Disable Time Machine and confirm no process has the volume mounted.
- Start read-only. Milestone 1 parses and reports every snapshot, node, extent, clone check, and reclaimable 64 MiB band, and writes nothing.
- Every write mode needs a `--dry-run` that prints the exact objects and blocks it would write, and an explicit commit flag.
- Validate after every write with macOS `/sbin/fsck_apfs -n`. Mount every snapshot, verify the target file is gone from the intended snapshots, and verify every other file's SHA-256 hash is unchanged.
- Run a **reaper stress test** on edited test copies: delete edited snapshots with `diskutil apfs deleteSnapshot` in multiple orders (oldest-first, middle-first, newest-first) and run `fsck_apfs -n` after each deletion. A dormant `extentref` bug can pass `fsck_apfs -n` immediately and fail months later when Time Machine thins old snapshots.
- Confirm Time Machine still lists, browses, and restores from the edited image, completes a new incremental backup on top of it, and passes `fsck_apfs -n` and `hdiutil compact`.
- Ship any wrapper shell scripts compatible with macOS `/bin/bash` 3.2. Use **Rust** for the core binary (type-safe newtypes for `PAddr`, `Oid`, `Xid`, `BlockNum`, explicit little-endian parsing, memory safety, and fast traversal of 6 TB B-trees).

## Design document contents (`docs/design.md`)

1. The on-disk model relied on, with each structure tied to its reference page or fixture hex evidence (including any macOS fields added after the 2020 spec).
2. Step-by-step algorithm for removing a file's versions across snapshots: CoW node copying, backdated `o_xid` / fresh-OID omap updates, `DIR_STATS` and superblock counter updates, delta `extentref` cancellation, CAB/CIB space manager updates, and non-destructive checkpoint commit.
3. Failure matrix: mid-write interruption / SMB drop at each step, checksum mismatch, refcount underflow, in-flight reaper job (`nx_reaper_oid`), extent shared with a non-target file (clones / hard links), APFS native encryption detected, unparseable snapshot metadata, and an image from another macOS version.
4. Validation plan and fixture matrix:
   - Small disposable APFS volumes with snapshots made by `tmutil` and Time Machine, covering cloned files, sparse files, multi-extent files, hard links, `DIR_STATS`, and compressed files.
   - A local **sparse 16 TB `.sparseimage`** fixture (tiny on disk) to force real Space Manager CABs and multi-level B-trees.
   - Reaper deletion tests (oldest, middle, newest) and post-edit incremental Time Machine backup tests.
5. Milestones with done-when checks and effort estimates (see [FEASIBILITY.md](FEASIBILITY.md) for current estimates).
6. Open questions requiring an owner decision (such as accepting stale byte counts in `backup_manifest.plist` or handling APFS native encryption if present).

## Out of scope

Deleting whole backups (`tmutil delete` already does that), rebuilding history into a new image, and HFS backup disks.
