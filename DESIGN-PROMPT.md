# Design prompt: remove one file from APFS Time Machine snapshots in place

You are designing and building `apfs-snapshot-prune`, an offline tool that deletes every version of one file (or folder) from the existing snapshots of an APFS Time Machine backup volume. It edits the volume's on-disk structures directly, because macOS offers no way to do it: APFS snapshots are read-only, the kernel only mounts them read-only, and `tmutil delete -p` works only on the old HFS backup format.

Your first deliverable is a design document (`docs/design.md`) that a reviewer can approve before any code writes to a disk. Build only after the design is approved.

## The motivating case

```
NAS (Synology, btrfs)  ─SMB─▶  "Dunkin' Idaho.sparsebundle"  (encrypted AES-256, 64 MiB bands, 16 TB logical)
                                  └─ APFS container ─▶ volume "Backups of Dunkin' Idaho (6)"  (6.0 TB used)
                                        └─ 64 snapshots  com.apple.TimeMachine.<YYYY-MM-DD-HHMMSS>.backup
```

- One file, `/Users/samuelreed/Parallels/win11-aim-data.hdd/win11-aim-data.hdd.0.{5fbaabe3-6958-40ff-92a7-860e329aab41}.hds` (a Windows VM data disk), appears in 57 of the 64 backups as 31 distinct versions of 11.3 to 38.6 GiB. Time Machine stores each changed version as a full copy, so the file holds 532.5 GiB of the volume.
- 19 of those versions exist in only one snapshot each (306.6 GiB). Deleting whole backups would free them but would also lose everything else in those backups. The owner wants to keep the history and drop only this file.
- The measurement method: mount each snapshot read-only with `mount_apfs -o rdonly,nobrowse -s <snapshot> /dev/diskNs1 <dir>` (works without root) and record the file's mtime and size per snapshot. Reuse it as the "before" and "after" check.

## What a backup snapshot contains (observed on this volume)

```
snapshot root
├── <date>.backup/                   xattrs: com.apple.backup.SnapshotNumber, SnapshotVersion,
│   ├── .com.apple.timemachine.checkpoint     com.apple.backupd.SnapshotState, SnapshotStartDate,
│   ├── .special_paths.plist                  SnapshotCompletionDate, SnapshotTotalBytesCopied, SnapshotType
│   └── Macintosh HD - Data/         xattrs: com.apple.backupd.SnapshotVolumeUUID, VolumeBytesUsed,
│                                            SnapshotVolumeFSEventStoreUUID, SnapshotVolumeLastFSEventID, ...
├── backup_manifest.plist            per-backup stats, including "changed" and "propagated" byte counts
└── com.apple.TimeMachine.inheritance.plist
```

`backup_manifest.plist` records byte totals per backup. Decide in the design whether those totals must be corrected after a file is removed, and what Time Machine does when they disagree with the data.

## What has to change on disk

APFS keeps each snapshot as a metadata record (`apfs_snap_metadata`: `sblock_oid`, `extentref_tree_oid`, name, xid) that points to a frozen copy of the volume superblock. The superblock reaches the filesystem tree through the object map (omap), whose entries are keyed by `(oid, xid)`. Filesystem tree nodes are copy-on-write, so unchanged nodes are probably shared between consecutive snapshots and the live volume. Treat that sharing as an inference until you confirm it.

Removing a file version from snapshot S means, at minimum:

1. Finding every snapshot that references the target inode and its extents.
2. Writing new copies of the filesystem tree nodes that hold the file's inode, directory, xattr, and file-extent records, for each affected snapshot only. No other snapshot and not the live volume may see the change.
3. Adding object map entries for the new nodes at the right xid without disturbing entries that later snapshots resolve.
4. Decrementing reference counts on the file's physical extents (`j_phys_ext_val_t.refcnt`, the per-snapshot extent reference trees), and freeing blocks that no snapshot references any more through the space manager.
5. Recomputing the Fletcher-64 checksum of every object written, and committing through a new checkpoint so an interrupted run leaves the previous checkpoint valid.

The design must say how each step works, which structures it reads and writes, and how APFS's own snapshot deletion (the container's reaper, which merges extents into the following snapshot) does the equivalent work. That code path is the closest model of a correct edit.

## Sources to start from

| Source | Use |
|---|---|
| Apple File System Reference: https://developer.apple.com/support/apple-file-system/Apple-File-System-Reference.pdf | object map, snapshot tree, `omap_snapshot_t`, `j_phys_ext_val_t`, space manager, checkpoints, checksums |
| https://github.com/linux-apfs/linux-apfs-rw | the only public APFS writer (experimental, "real risk of data corruption"); mounts snapshots read-only via `snap=` |
| https://github.com/linux-apfs/apfsprogs | `apfsck` checks snapshot metadata, superblocks per snapshot, and the space manager; candidate validator |
| https://github.com/sgan81/apfs-fuse | read-only parser |
| Sleuth Kit `apfs_snap_metadata` docs; Eclectic Light articles on APFS snapshots and Time Machine on APFS | snapshot metadata layout; reaper behavior; Time Machine's backup structure |

No public code or paper edits data inside an APFS snapshot. Expect to confirm layouts on real images, not only from documentation.

## Constraints

- Never write to the owner's real image. Every write targets a copy. The NAS can make a full copy at almost no space cost with `cp -a --reflink=always` (btrfs), which has been done for this image before.
- The tool runs offline against an attached, unmounted volume: `hdiutil attach -nomount` decrypts the sparsebundle and exposes `/dev/rdiskN`. Time Machine must be disabled, and no process may have the volume mounted.
- Start read-only. The first milestone parses and reports which snapshots, nodes, and extents a removal would touch, and writes nothing.
- Every write mode needs a dry run that prints the exact objects it would write, and a separate flag to commit.
- Validate after every write with `fsck_apfs -n` on macOS and `apfsck` where it applies. Then mount every snapshot, confirm the target file is gone from the intended snapshots, and confirm every other file's content hash is unchanged.
- Finally, confirm that Time Machine still lists, browses, and restores from the edited image, and that a new backup completes on it.
- Ship shell or scripts that run under macOS `/bin/bash` 3.2 if they run on a Mac. The core can be Rust, Go, C, or Python. Pick one, and say why.

## Design document contents

1. The on-disk model you rely on, each structure with its reference page or the image evidence that confirmed it.
2. The algorithm for removing one inode's versions from a set of snapshots, step by step, including how shared nodes are copied and how refcounts and free space are updated.
3. A failure matrix: interruption at each step, a checksum mismatch, a refcount underflow, an extent shared with a file that is not the target (clones), a snapshot the tool cannot parse, and an image from another macOS version.
4. The validation plan and the fixture images: small disposable APFS volumes with snapshots made by Time Machine and by `tmutil`, covering cloned files, sparse files, and compressed files.
5. The milestones, each with a done-when check, and an estimate. Earlier research put a read-only parser at 2-3 engineer-weeks, the validated writer at 6-10, and validation against Time Machine images at 2-3 more. Confirm or correct those numbers.
6. Open questions that need the owner, such as accepting stale byte counts in `backup_manifest.plist`.

## Out of scope

Deleting whole backups (`tmutil delete` already does that), rebuilding history into a new image, and HFS backup disks.
