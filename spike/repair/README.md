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

The copy was attached read-only. The folder's inode says 3 children; 2 entries survive. The lost entry is the parent's slot key, and inode 48262764 in live and snapshots 62 to 65 carries that name and that parent folder. It was found through snapshot 61, where the same file sits in the previous folder. The key built from it equals the parent's slot key. `rebuilt-block.bin` is the one-entry node that would replace block 498927471 (checked: checksum valid, decodes). `damaged-block.bin` is the undo copy. The only guess is `date_added`, copied from a sibling. **Nothing was written to the real volume.**

A clean `fsck_apfs` after such a repair says nothing about file contents: APFS does not checksum them, and a lost write inside a file would leave no trace. Comparing files with their originals is the only check. `compare_files.py` reads the newest snapshot through the raw device and compares files whose size and modification time still match the Mac. Over objids 55,560,000 to 55,619,650 (around the damaged folder, 55593475): 6,122 equal, 10 different, 3.4 GB read. All 10 are SQLite `-shm` files, which change without updating their modification time. Files under 8 KiB or over 32 MiB (17,473), and those changed or gone since, were not compared, so this is a sample, not a proof.

- Only the directory-entry case was rebuilt. Not tested: the 64-entry mixed leaf, a Time Machine cycle on the rebuilt image, and the real volume.

Logs are in this folder. `rebuild.py` reads the fixture original only to compare; the rebuild itself uses the damaged image.
