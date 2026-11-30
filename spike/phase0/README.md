# Phase 0 spike

This spike edits filesystem trees inside retained APFS snapshots. It passes go-apfs-v3's userspace ownership check. **Neither `fsck_apfs` nor the kernel has tested its output yet**, and its fixtures are `asr` snapshots, not Time Machine backups.

**Run `guest.sh` only in a disposable macOS guest.** An edited image can panic the kernel, even on `hdiutil attach -nomount`.

| File | Purpose |
|---|---|
| `mutate_frozen.go` | Edits the trees; copy into `apfs/` in go-apfs-v3 |
| `main.go` | Builds one edited image; copy into `cmd/spike/` |
| `guest.sh` | Runs `fsck_apfs -n`, mounts and hashes each snapshot, then deletes snapshots in two orders |

Base: go-apfs-v3 commit `d5d8bb3ed221471b30fd8aea1aff80ea2265a499` (MIT). Fixtures: macOS 27 `snapshot-history` images in release `fixtures/2026.10.22-39822750233`.

## Userspace results, 2026-11-30

| Case | apfs.after | apfsx.after | apfs.live |
|---|---|---|---|
| Relocate one leaf path | pass | pass | not run |
| Remove from one snapshot | pass | pass | not run |
| Remove a file everywhere, freeing its data | pass | pass | pass |
| Future `o_xid` (must fail) | rejected | rejected | not run |
