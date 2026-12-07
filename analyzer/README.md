# apfs-analyze & apfs-prune

Offline APFS container analyzer (`apfs-analyze`) and copy-on-write snapshot pruner (`apfs-prune`) for raw images and `/dev/rdiskN` devices with 4 KiB APFS containers. It accepts a whole container or finds one inside a GPT-partitioned image. The Rust crate uses `#![forbid(unsafe_code)]` and zero external dependencies.

```sh
# Read-only analysis
apfs-analyze info IMAGE --json
apfs-analyze versions IMAGE /absolute/path --json
apfs-analyze versions IMAGE --suffix Data/vm.hds 'Macintosh HD - Data/vm.hds' --json
apfs-analyze plan-size IMAGE --suffix Data/Users/admin/Data/vm/vm.hds --json
apfs-analyze plan-size IMAGE /absolute/path --band-size 67108864 --json

# Offline CoW snapshot pruning (files, multiple paths, or --recursive directories)
apfs-prune info IMAGE [--json]
apfs-prune plan IMAGE [--suffix] [--recursive] [--snapshots-only] [--band-size BYTES] [--image-offset BYTES] PATH... [--json]
apfs-prune commit IMAGE [--suffix] [--recursive] [--snapshots-only] --plan DIGEST --commit [--journal PATH] PATH... [--json]
apfs-prune undo IMAGE --journal PATH --commit [--json]
```

## `apfs-prune` design & safety guarantees

- **Two-phase commit:** `plan` is read-only and computes a deterministic SHA-256 digest over container UUID, checkpoint XID/block, target paths, per-view edits, and freed physical ranges. `commit` re-plans, refuses if the image changed or any admission gate fails, and requires both `--plan DIGEST` and `--commit`.
- **Recursive directory pruning:** `--recursive` collects all descendant files, subdirectories, symlinks, inline and stream-backed xattrs, and intra-subtree clones/hard links. Any extent, data stream, or hard link shared with a non-target file outside the pruned set is refused before any write.
- **Copy-on-write across snapshots and live:** Allocates fresh virtual OIDs with backdated `o_xid = ok_xid = snap_xid` and `ov_size=4096` deleted markers at the next view, closes over shared B-tree nodes across all views (including live), surgically rebases overlapping delta `extentref` records, updates 16 TB CAB/CIB Space Manager bitmaps and IP bitmap rings, queues freed blocks into `SFQ_IP`/`SFQ_MAIN`, and writes in 4 ordered stages with `sync_all()` after each stage.
- **Rollback:** `--journal PATH` records pre-images of every overwritten block with a SHA-256 manifest; `undo` restores the exact pre-commit state and refuses if the image was modified afterward.

Run unit and synthetic container tests with:

```sh
cargo test --test writer_unit
```

`--suffix` resolves the path below the single top-level `*.backup` or
`*.previous` directory in each view. The path commands expect one APFS volume.
A version groups views with matching inode, private stream ID, size, mtime and
extents. Physical block addresses are relative to the APFS container.

Give more than one PATH when the file moved between backups. A view that holds
two of the paths is refused. An image with more than one APFS partition is also
refused.

`plan-size` estimates removal from the snapshots. Live keeps its file and can
join the metadata rewrite plan through sharing. `freed_now_bytes` counts file
data whose final reference would disappear. `held_by_live_bytes` counts
otherwise reclaimable snapshot data that live still references.
`admitted: false` means the plan contains a refusal, even if the read and the
space estimate succeeded.

`container` names the checkpoint that was read (`xid`, `checkpoint_block`).
`newer_checkpoint_blocks` lists blocks from a later transaction that the analyzer
could not use, with the reason. When the list is not empty, the output describes
an older state of the container, and `plan-size` is not admitted. Only
`plan-size` refuses; `info` and `versions` report the list and exit 0.

The evidence comes from block 0, the descriptor ring and the checkpoint data
ring. Data-ring blocks count only when their checksum is valid. A newer
checkpoint that left nothing readable in those places is not detected. The data
ring scan is not counted in `blocks_read`.

Band boundaries are measured from the start of the image. A raw device hides its
position in the image, so `plan-size` on a device needs `--image-offset BYTES`.
It is added to the partition offset the analyzer finds, so use 0 for a
whole-disk device or a container that fills the image. The analyzer checks
whole bands intersecting the data projected to be freed, and counts how many
would become fully free. It uses current space-manager bitmaps and projected
file-data releases. A later transaction can consume space for replacement
metadata, and sparsebundle compaction has its own requirements.

The tests read the Phase 0 images and fail when one is missing:

```sh
APFS_FIXTURES=/path/to/fixtures cargo test
```

`APFS_FIXTURES` holds `matrix/` and `tm/`. The images come from
`spike/phase0/`.

The layouts draw on the Apple File System Reference as cited by go-apfs-v3
(checkpoint structures pp. 26–27 and 40–42, physical extent references p. 103)
and the Phase 0 fixtures. The analyzer code uses MIT. The embedded Unicode 16
data has its own notice in `UNICODE-LICENSE`. Regenerating that data is optional
and requires Python with Unicode 16.0.0.
