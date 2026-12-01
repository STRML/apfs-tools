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
- Only the directory-entry case was rebuilt. Not tested: the 64-entry mixed leaf, a Time Machine cycle on the rebuilt image, and the real volume.

Logs are in this folder. `rebuild.py` reads the fixture original only to compare; the rebuild itself uses the damaged image.
