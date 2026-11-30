# Phase 0 spike

This spike edits filesystem trees inside retained APFS snapshots. On macOS 27.2 in a guest, `fsck_apfs` accepted every edit, and the kernel then mounted and deleted the edited snapshots cleanly. The fixtures are two-snapshot `asr` images with no volume role, so **this says nothing about Time Machine**.

**Run `guest.sh` only in a disposable macOS guest.** An edited image can panic the kernel, even on `hdiutil attach -nomount`.

| File | Purpose |
|---|---|
| `mutate_frozen.go` | Edits the trees; copy into `apfs/` in go-apfs-v3 |
| `main.go` | Builds one edited image; copy into `cmd/spike/` |
| `guest.sh` | Runs `fsck_apfs -n`, mounts and hashes each snapshot, then deletes snapshots in two orders |

Base: go-apfs-v3 commit `d5d8bb3ed221471b30fd8aea1aff80ea2265a499` (MIT). Fixtures: macOS 27 `snapshot-history` images in release `fixtures/2026.10.22-39822750233`.

## Results, 2026-11-30

Each row ran on `apfs.after` and `apfsx.after` with the same outcome.

| Case | go-apfs-v3 check | `fsck_apfs -n` | Files per snapshot | `deleteSnapshot`, oldest or newest first |
|---|---|---|---|---|
| Unedited control | pass | pass | baseline | pass |
| Relocate one leaf path | pass | pass | identical | pass |
| Remove `binary.bin` from one snapshot | pass | pass | 1 gone, others identical | pass |
| Remove `empty` from both snapshots, kept live | pass | pass | 2 gone | pass |
| Remove `binary.bin` and `clone.bin` everywhere | pass | pass | 4 gone | pass |
| Same, without object-map deletion markers | pass | pass | 4 gone | **orphan omap warnings** |
| Future `o_xid` (must fail) | rejected | rejected: `invalid o_xid (0x13, expected 0x10)` | does not mount | fails until the edited snapshots are gone |

The no-marker row matters most: it passes `fsck_apfs` at first, then breaks when the kernel deletes a snapshot. A fresh OID needs a deleted marker, with `ov_size` 4096, at the next view's transaction. An `ov_size` of 0 is rejected.

## Independent ownership check

apfs-rescue's `refcheck.py` (run in the guest, plain mode) passes all 14 images. On `apfs.after`, the unexplained part of its allocation totals is the same -1 block in the control and in the relocate, single-snapshot, and full-removal images, so it shows no leaked blocks. It also passes the no-marker and future-xid images: it checks block ownership, so it does not see object-map or transaction errors.

## Not tested

- A snapshot deleted from the middle of a chain (the fixtures have two)
- Directory statistics, encrypted volumes, multi-terabyte containers, or CABs
- Backup-role volumes and Time Machine itself
