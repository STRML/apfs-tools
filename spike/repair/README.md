# Repair experiment, 2026-12-01

Fixture: the 20 GB Time Machine image `tm/base.raw` (four backups). `mkdamage.py` overwrites one live-and-snapshot-shared leaf of the filesystem tree with random bytes. The real damaged leaf is the same shape: a directory-entry leaf shared by several snapshots and live. Everything ran in a disposable macOS 27.2 guest. No real volume was written.

| Case | Result |
|---|---|
| `fsck_apfs -n`, 4-entry leaf damaged | exit 8; same errors as the real volume. Key count is low by 4 |
| `fsck_apfs -n`, 64-entry leaf damaged | exit 8; key count is low by 64 |
| `fsck_apfs -y`, both | **not repaired**: exit 8, "Unable to perform deferred repairs without full space verification". It changed the live tree's counters, and left the bad node and the missing files |
| `rebuild.py`, 4-entry leaf | `fsck_apfs -n` exit 0, 4 snapshots, 0 problem lines; every file hash in live and all snapshots equals the control |

- The key-count shortfall equals the number of entries in the leaf (4 and 64 here), so the real leaf (shortfall 1) held one entry.
- `rebuild.py` gets the missing entries from inodes whose parent is the directory and which no surviving entry names. The key hash formula matched 10 of 10 surviving entries. The first rebuilt key must equal the parent node's slot key, and it did. The rebuilt entries equal the originals. 64 bytes of the node differ in layout.
- Lost and guessed: `date_added`, taken from sibling entries (all the same here; it matched the original).
## Read-only dry run on the real copy

The copy was attached read-only. The folder's inode says 3 children; 2 entries survive. The lost entry is the parent's slot key, and inode 48262764 in live and snapshots 62 to 65 carries that name and that parent folder. It was found through snapshot 61, where the same file sits in the previous folder. The key built from it equals the parent's slot key. `rebuilt-block.bin` is the one-entry node that would replace block 498927471 (checked: checksum valid, decodes). `damaged-block.bin` is the undo copy. The only guess is `date_added`, copied from a sibling. The dry run wrote nothing.

A clean `fsck_apfs` after such a repair says nothing about file contents: APFS does not checksum them, and a lost write inside a file would leave no trace. Comparing files with their originals is the only check. `compare_files.py` reads the newest snapshot through the raw device and compares files whose size and modification time still match the Mac. Over objids 55,560,000 to 55,619,650 (around the damaged folder, 55593475): 6,122 equal, 10 different, 3.4 GB read. All 10 are SQLite `-shm` files, which change without updating their modification time. Files under 8 KiB or over 32 MiB (17,473), and those changed or gone since, were not compared, so this is a sample, not a proof.

## Write and `fsck_apfs` on the real copy

On 2026-12-01, in the disposable guest, `rebuilt-block.bin` replaced block 498927471 of the NAS copy `prune-copy.sparsebundle`. The script wrote only after it confirmed that the block on disk matched `damaged-block.bin`. This was the only write. Nothing wrote to the original bundle, and the Mac never attached the edited copy.

| Run | Result |
|---|---|
| `fsck_apfs -n` before the write (2026-11-30) | exit 8: `invalid o_cksum` on oid `0x1165657`, `bt_key_count` off by one, "found to be corrupt and cannot be repaired" |
| `fsck_apfs -n` after the write, read-only attach, 2026-12-01 12:39 to 2026-12-02 04:32 EST (57,191 s) | exit 0. It checked all 65 snapshots, the fsroot and extent ref trees, and allocated space, and printed 0 lines with `warning`, `error`, `invalid` or `corrupt`. Volume and container "appear to be OK" ([real-copy-fsck.log](real-copy-fsck.log)) |

Read-only checks in the guest after `fsck_apfs` (2026-12-02):

| Check | Result |
|---|---|
| Kernel lookup in the repaired folder (55593475), live and snapshot 65 | `ls` lists 3 children, as the folder's inode says. The rebuilt entry `DE6D276D-...` resolves by name to inode 48262764 and reads |
| Git pack files, SHA-256 against the Mac's copies | 52 equal, 0 different (26 from snapshot 1 of 2024-07-24, 26 from snapshot 65); 14 skipped because the Mac's copy is gone or changed size; 0.89 GB read |
| `tmutil restore` of one pack file from snapshot 1 | exit 0, hash equal |

The copy is not trusted yet. No new Time Machine backup has run on it, and a guest cannot reach it the way Time Machine needs. A rehearsal in a fresh guest on the gate 1d fixture (an encrypted bundle another guest made), reached through the Tart shared folder like the real copy, found:

| Attempt | Result |
|---|---|
| `tmutil setdestination -a` on the attached bundle's mounted volume | refused: "Operation not supported (error 45)" |
| `tmutil inheritbackup` on that mounted volume | "Successfully inherited machine store" |
| `tmutil inheritbackup` on the bundle path | hung over 10 minutes in the disk image service; stopped |
| The guest's own SMB server sharing the shared folder | refused: `mount_smbfs` "Invalid argument"; the same server shares a folder on the guest's disk |

So a backup onto the copy needs the guest to mount the NAS share itself, or Sam's Mac to use the copy.

### One backup on a second copy

A second reflink copy went into its own NAS share, `tm-test`, with its own user. Guest `tmt1` mounted that share over SMB, and the image password went into the guest's System keychain. `tmutil inheritbackup` on the bundle path renamed the bundle to the guest's name and took about 18 minutes. Then `tmutil startbackup --block` ran on 2026-12-02.

| Step | Result |
|---|---|
| Pre-mount check by backupd | `fsck_apfs -q -x` exit 0 |
| Backup | succeeded, 21.1 MB, snapshot `2026-12-02-172411` |
| Cleanup by backupd | deleted `2026-11-26-074705.interrupted` and `2026-11-30-091355.previous`; the second took 90 minutes |
| Thinning | removed `2026-11-29-094810` and `2026-11-29-110418` |
| Snapshots | 65 before, 64 after |
| Block 498927471 | still holds the rebuilt node |

The full read-only `fsck_apfs -n` on the backed-up copy started at 19:01 UTC.

- Only the directory-entry case was rebuilt. Not tested: the 64-entry mixed leaf, and a Time Machine restore of a file from the rebuilt image.

Logs are in this folder. `rebuild.py` reads the fixture original only to compare; the rebuild itself uses the damaged image.
