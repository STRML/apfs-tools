![apfs-tools](assets/header.svg)

# apfs-tools

Offline tools for inspecting, measuring, repairing, and (WIP) pruning APFS Time Machine backup snapshots.

macOS mounts APFS snapshots read-only, exposes no API to prune a path across snapshots, and `fsck_apfs -y` cannot repair a corrupt directory-entry leaf shared across snapshots. This repo brings together the working tools built to inspect real multi-TB Time Machine sparsebundles, measure per-file snapshot cost, and repair single-leaf snapshot tree corruption.

## Tools

| Directory | Status | What it does |
|---|---|---|
| [repair/](repair/README.md) | Proven in production | Diagnose and rebuild a single damaged directory-entry B-tree leaf (`invalid o_cksum` / `bt_key_count` mismatch) in an APFS snapshot tree. Proven on a 16 TB Time Machine sparsebundle with 65 snapshots (passed full `fsck_apfs -n`, live cutover, 3 real backups, 5/5 `tmutil restore` checks, and macOS `HealthCheckFsck` exit 0). |
| [analyzer/](analyzer/README.md) | Working (read-only) | Offline Rust CLI (`apfs-analyze`) that parses APFS containers, OMAPs, snapshots, fsroot, delta `extentref`, and Space Manager directly from a raw disk image or `/dev/rdiskN` to report exact reclaimable blocks and whole 64 MiB sparsebundle bands for a target path. |
| [tm-file-versions/](tm-file-versions/tm-file-versions.py) | Working (read-only) | Stdlib Python script that mounts APFS Time Machine snapshots read-only (no sudo), follows volume renames via `com.apple.TimeMachine.inheritance.plist`, and reports logical and allocated space pinned by a path across snapshots. |
| [docs/design.md](docs/design.md) & [FEASIBILITY.md](FEASIBILITY.md) | Design / WIP | Verified APFS on-disk structures, Phase 0 mutation proofs ([spike/phase0/](spike/phase0/README.md)), and the specification for the offline snapshot-pruning CoW writer. |

## Safety rules

- Never run any disk-modifying tool against an original backup image. Target a copy (for example, `cp -a --reflink=always` on Btrfs).
- Stop Time Machine before touching a bundle (`sudo tmutil disable && tmutil stopbackup`).
- Never run `tmutil verifybackups` on a suspect sparsebundle: `backupd` can delete disk images that fail verification.
- Never attach an edited APFS image on your host Mac. Rehearse and verify edits inside a disposable macOS VM (for example, via Tart).
- Treat both `/sbin/fsck_apfs -n` (exit 0 and 0 warning/error lines) and `diskutil apfs deleteSnapshot` as mandatory pass gates.

## License

MIT
