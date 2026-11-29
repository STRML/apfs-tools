# apfs-snapshot-prune

Offline tool (design & feasibility stage) to delete every version of a specific file from existing APFS Time Machine backup snapshots in place.

macOS mounts APFS snapshots read-only, exposes no API to prune a path across snapshots, and dropped `tmutil delete -p` when Time Machine moved from HFS+ to APFS. If a multi-gigabyte VM disk image slipped into Time Machine before you excluded it, your only built-in option is deleting entire historical backups.

**Status:** Design and feasibility phase. No disk-writing code exists yet.

## The problem

```text
64 Time Machine snapshots (6.0 TB used in a 16 TB encrypted .sparsebundle)
  `-- 1 VM disk image (.hds): 57 snapshots, 31 versions (11.3-38.6 GiB each)
        |-- 532.5 GiB total held by this single file
        `-- 306.6 GiB in 19 versions unique to one snapshot each
```

Deleting whole snapshots would reclaim those 306.6 GiB only by erasing every other file backed up on those dates.

## Documents

| Document | Purpose |
|---|---|
| [DESIGN-PROMPT.md](DESIGN-PROMPT.md) | Architecture brief, on-disk structures to mutate, constraints, validation suite, and `docs/design.md` checklist |
| [FEASIBILITY.md](FEASIBILITY.md) | Critical technical review, six APFS traps, V1/V2 scope split, effort estimates, risk matrix, and go/no-go gates |
| `docs/design.md` *(planned)* | Full on-disk specification verified against fixture hex dumps; required before writing any disk-modifying code |

## Planned workflow

1. Phase 0 (feasibility spike): confirm whether the target sparsebundle's inner APFS volume is unencrypted (`diskutil apfs list`), and prove on a ~100 MiB macOS APFS snapshot fixture that a minimal retroactive edit passes `/sbin/fsck_apfs -n` and survives `diskutil apfs deleteSnapshot` (kernel reaper).
2. Phase 1 (`docs/design.md`): document verified struct layouts, backdated-XID / fresh-OID OMAP edits, delta `extentref_tree` cancellation, `DIR_STATS`, 16 TB Space Manager CABs, and non-destructive CoW commits.
3. Phase 2 (read-only Rust CLI): parse container, OMAP, snapshots, fsroot, delta `extentref`, and Space Manager; report touched nodes, clone conflicts, logical bytes freed, and exact whole 64 MiB sparsebundle bands reclaimable by `hdiutil compact`.
4. Phase 3 (dry-run & CoW writer): implement offline pruning with `--dry-run`, a local undo journal, and automated `fsck_apfs -n` + reaper + sparse 16 TB tests.
5. Phase 4 (Time Machine validation): verify browse, restore, a fresh incremental Time Machine backup, and `hdiutil compact` on local fixtures before touching a reflink copy of a real backup.

## Safety rules

- Never run against an original backup image. Target a copy (for example, `cp -a --reflink=always` on btrfs).
- Run strictly offline against an unmounted `/dev/rdiskN` (`hdiutil attach -nomount`) with Time Machine disabled.
- Never overwrite blocks referenced by the prior APFS checkpoint.
- Treat both `/sbin/fsck_apfs -n` and `diskutil apfs deleteSnapshot` (in oldest, middle, and newest order) as mandatory pass gates.
