# Phase 0 spike

This spike edits filesystem trees inside retained APFS snapshots. On macOS 27.2 in a guest, `fsck_apfs` accepted every edit, and the kernel then mounted and deleted the edited snapshots cleanly. A small real Time Machine disk then survived an edit plus a full backup, restore and thinning cycle, with no `fsck_apfs` warnings. Scale is untested: the Time Machine disk is 20 GB with four backups.

**Run `guest.sh` only in a disposable macOS guest.** An edited image can panic the kernel, even on `hdiutil attach -nomount`.

| File | Purpose |
|---|---|
| `mutate_frozen.go` | Edits the trees; copy into `apfs/` in go-apfs-v3 |
| `main.go` | Builds one edited image; copy into `cmd/spike/` |
| `spike_dump.go`, `evidence.txt` | Read-only dump of Apple-written images, and its output |
| `fork.patch` | Lets go-apfs-v3 accept the Backup role (`0x180`) and snapshot-COW-exempt inodes |
| `mkbackups.sh`, `hashall.sh`, `tmgate.sh` | Make the Time Machine fixture, hash every backup, run the cycle |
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

## Time Machine gate, 2026-11-30

The fixture is a Backup-role, case-sensitive, unencrypted 20 GB disk with four real backups holding three versions of a 24 MB `vm.hds`. The edit removes it from all four.

| Step | Unedited control | Edit without sharing closure | Edit with sharing closure |
|---|---|---|---|
| `fsck_apfs -n` after the edit | clean | clean | clean |
| All other files, all backups | identical | identical | identical |
| `tmutil restore` from an old backup | pass | not tested | pass |
| Next backup, then one with a changed `vm.hds` | clean | **orphan omap warnings** | clean |
| Thin a middle backup, then the oldest | clean | orphan omap warnings | clean |

The middle column is the second defect that `fsck_apfs` alone did not show. The newest snapshot and the live volume shared a tree node. The edit moved the snapshot off it and left live behind, and the next backup's rewrite then orphaned the old version. **Every view that shares a replaced node, live included, must move off it in the same transaction.**

The live volume keeps the newest version until Time Machine drops it, so the edit freed 48 MB of 72 MB. Rerunning the whole `asr` matrix with the closure gave the same results as the table above.

### Hardened gate

`tmgate.sh` now asserts and prints a verdict. It also fills the container with 20 GB of random data while all four originals exist, rehashes every file, and checks again, so a block freed too early would show up.

| Run | Verdict | Notes |
|---|---|---|
| Unedited control, within an hour of the backups | pass | 5 snapshots after the next backup |
| Unedited control, later | pass | 2 snapshots after the next backup; Time Machine thinned the rest |
| Remove `vm.hds` everywhere, live included | pass | Frees all 72 MB |
| Remove `vm.hds` from one middle backup only | pass | Others unchanged; thinning matched the later control |

Two earlier control runs failed because of harness bugs (a disk-enumeration race, and an `fsck` on a mounted container). Both were fixed and rerun.

The edit without sharing closure is the one case that only the next backup exposed. It ran on the earlier script only.

## Network gate (Gate 1d), 2026-11-30

`smbgate.sh` runs the Time Machine cycle on an encrypted sparsebundle over SMB. Time Machine made the bundle and its first four backups. The container was then shrunk from 16 TB to 100 GB, because go-apfs-v3 cannot load 16 TB, and the bundle was converted to AES-256. Time Machine added a fifth backup. The guest serves the share to itself, because Tart guests cannot reach each other. The edit removes `vm.hds` from all five snapshots and leaves live alone: 159 changed blocks, written through the SMB mount.

| Step | Unedited control | Edit | Edit without sharing closure |
|---|---|---|---|
| `fsck_apfs -n` after the edit | clean | clean | clean |
| Other files, all five snapshots | baseline | identical, 5 gone | identical, 5 gone |
| Time Machine full verification, four times | pass | pass | **pass** |
| Two backups, then `fsck_apfs -n` after each | clean | clean | **orphan omap warnings** |
| `tmutil restore` from an old backup | pass | pass | pass |
| Thin a middle and the oldest backup, then `fsck_apfs -n` | clean | clean | orphan omap warnings |
| Remaining original backups rehashed | identical | identical | identical |

What Time Machine runs, read from its log:

- On a normal mount: `fsck_apfs -q -x`, a quick check.
- On `tmutil verifybackups` (undocumented) with the image detached: `fsck_apfs -n -x`. `VerificationState` in `com.apple.TimeMachine.MachineID.plist` goes to 0, then to 1 on success, and `VerificationDate` is updated. Backdating `VerificationDate` alone did not trigger it.
- **It keeps only the exit status.** The no-closure image has orphan mappings and Time Machine still reports success, so its verification cannot stand in for reading the `fsck_apfs` output.
- `backupd` contains the string `Deleting diskimage which failed backup verification`. No run here reached that path.

Earlier control runs failed on harness bugs: guest disk space, and a backup request that met Time Machine's own unmount after a verification (error 704). Both were fixed and all three images rerun.

## Not tested

- The Time Machine app interface
- A Synology server, 64 MiB bands, `hdiutil compact`, or a connection drop during the write
- Crash safety: the commit path never flushes
- Directory statistics, encrypted volumes, multi-terabyte containers, or CABs
