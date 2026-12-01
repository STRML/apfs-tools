# apfs-analyze

Read-only analyzer for raw images of 4 KiB APFS containers. It accepts a whole
container or finds one inside a partitioned image. The Rust build uses only the
standard library.

```sh
apfs-analyze info IMAGE --json
apfs-analyze versions IMAGE /absolute/path --json
apfs-analyze versions IMAGE --suffix Data/vm.hds 'Macintosh HD - Data/vm.hds' --json
apfs-analyze plan-size IMAGE --suffix Data/Users/admin/Data/vm/vm.hds --json
apfs-analyze plan-size IMAGE /absolute/path --band-size 67108864 --json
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
