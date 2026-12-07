![apfs-tools](assets/header.svg)

# apfs-tools

Offline tools for inspecting, measuring, repairing, and pruning APFS Time Machine backup snapshots.

macOS mounts APFS snapshots read-only, exposes no API to prune a path across snapshots, and `fsck_apfs -y` cannot repair a corrupt directory-entry leaf shared across snapshots. This repo brings together the offline tools built to inspect multi-TB Time Machine sparsebundles, measure per-file snapshot cost, repair single-leaf snapshot tree corruption, and prune files or recursive directory subtrees (such as `~/.tart` or Parallels VM disks) out of retained APFS snapshots.

## Tools

| Directory | Status | What it does |
|---|---|---|
| [repair/](repair/README.md) | Proven in production | Diagnose and rebuild a single damaged directory-entry B-tree leaf (`invalid o_cksum` / `bt_key_count` mismatch) in an APFS snapshot tree. Proven on a 16 TB Time Machine sparsebundle with 65 snapshots (passed full `fsck_apfs -n`, live cutover, 3 real backups, 5/5 `tmutil restore` checks, and macOS `HealthCheckFsck` exit 0). |
| [analyzer/](analyzer/README.md) | Working (`apfs-analyze` + `apfs-prune`) | Zero-dependency Rust crate (`#![forbid(unsafe_code)]`) providing both the read-only analyzer (`apfs-analyze`) and the offline copy-on-write snapshot pruner (`apfs-prune`). Supports single files, multiple paths, and recursive directories (`--recursive`, including internal APFS clones, symlinks, and stream-backed xattrs), 16 TB CAB/CIB Space Manager CoW updates, sharing closure, backdated snapshot OIDs with `ov_size=4096` deleted markers, surgical delta `extentref` rebasing, 4-stage ordered-flush commits, `--plan DIGEST --commit` gating, and bit-for-bit `--journal` undo. Verified on macOS 27.2 against real Time Machine fixtures (2 GiB 4-snapshot + 16 TiB CAB 2-snapshot: `fsck_apfs -n` exit 0 with 0 warnings, 100% container-fill SHA-256 verification, `tmutil restore`, post-prune incremental backup, and `tmutil delete` thinning). |
| [tm-file-versions/](tm-file-versions/tm-file-versions.py) | Working (read-only) | Stdlib Python script that mounts APFS Time Machine snapshots read-only (no sudo), follows volume renames via `com.apple.TimeMachine.inheritance.plist`, and reports logical and allocated space pinned by a path across snapshots. |
| [docs/design.md](docs/design.md) & [FEASIBILITY.md](FEASIBILITY.md) | Architecture & proofs | Verified APFS on-disk structures, Phase 0 mutation proofs ([spike/phase0/](spike/phase0/README.md)), and the specification for the offline snapshot-pruning CoW writer. |

## Quick start (`apfs-prune`)

```sh
cargo build --release --manifest-path analyzer/Cargo.toml

# 1. Inspect container and volume metadata (read-only)
./analyzer/target/release/apfs-prune info /path/to/copy.raw

# 2. Plan a prune (read-only) and get a deterministic plan digest
./analyzer/target/release/apfs-prune plan /path/to/copy.raw \
  --suffix --recursive Data/Users/alice/.tart "Macintosh HD - Data/Users/alice/.tart"

# 3. Commit against the verified digest with an undo journal
./analyzer/target/release/apfs-prune commit /path/to/copy.raw \
  --suffix --recursive Data/Users/alice/.tart "Macintosh HD - Data/Users/alice/.tart" \
  --plan <DIGEST> --commit --journal prune.undo

# 4. Optional rollback (refuses if the image changed since commit)
./analyzer/target/release/apfs-prune undo /path/to/copy.raw --journal prune.undo --commit
```

## Safety rules

- Never run any disk-modifying tool against an original backup image. Target a copy (for example, `cp -a --reflink=always` on Btrfs).
- Stop Time Machine before touching a bundle (`sudo tmutil disable && tmutil stopbackup`).
- Never run `tmutil verifybackups` on a suspect sparsebundle: `backupd` can delete disk images that fail verification.
- Never attach an edited APFS image on your host Mac. Rehearse and verify edits inside a disposable macOS VM (for example, via Tart).
- Treat both `/sbin/fsck_apfs -n` (exit 0 and 0 warning/error lines) and `diskutil apfs deleteSnapshot` as mandatory pass gates.

## License

MIT
