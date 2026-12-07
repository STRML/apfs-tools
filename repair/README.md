# apfs-snapshot-repair

Tools for diagnosing and repairing a single damaged directory-entry B-tree leaf in an APFS snapshot tree (such as a Time Machine sparsebundle) when `fsck_apfs` fails with `invalid o_cksum`, `bt_key_count` mismatch, and `"was found to be corrupt and cannot be repaired"`.

`fsck_apfs -y` does not repair a corrupt leaf shared across snapshots; in testing it altered live counters while leaving the bad node and missing entries intact. When the damaged block is a pure **directory-entry leaf**, the missing entries can be reconstructed from surviving inodes and the parent node's slot key, then written back as a single checksummed 4 KiB block. These tools handle that one shape and refuse everything else.

## Proven scope

- Tested on small synthetic Time Machine fixtures (4-entry damaged leaves: `fsck_apfs -n` exit 0, every file hash in live and all snapshots matching the undamaged control).
- Proven in production on a 16 TB encrypted Time Machine sparsebundle with 65 snapshots:
  - Read-only `fsck_apfs -n` after replacing 1 block: exit 0 across all 65 snapshots, 0 problem lines (15.9 h).
  - Guest Time Machine backup + `.interrupted` cleanup + thinning of 2 snapshots referencing the repaired block + full `fsck_apfs -n -c`: exit 0 across 64 snapshots plus deleted-snapshot residual states (17.2 h).
  - Live Mac cutover: 3 automatic Time Machine backups, 5/5 `tmutil restore` SHA-256 spot checks matching source files byte-for-byte, and macOS's own `HealthCheckFsck` (`fsck_apfs -n -x`, 6h 20m): exit 0, health state `1`.

## What it refuses

`apfsnode.py rebuild` fails closed unless every invariant agrees:

- The node is a level-0 pure directory-entry (`DREC`) leaf in a single folder.
- The folder inode's child count minus surviving entries equals `fsck_apfs`'s exact `bt_key_count` shortfall (`--entries N`).
- Every surviving entry's name hash matches the APFS case-sensitive NFD CRC32C formula and has no extra fields (such as hard-link metadata).
- The reconstructed entries' first key equals the parent index node's slot key byte-for-byte.
- The target block currently fails checksum verification (never overwrites an undamaged node).

It does **not** handle mixed leaves (directory entries plus inodes/extents), index nodes above level 0, multi-volume containers, or natively FileVault-encrypted APFS volumes (outer sparsebundle encryption via `hdiutil` is supported once attached).

## Tools

| Script | Role | Writes to image? |
|---|---|---|
| `bin/apfsnode.py` | Inspect a damaged oid, check neighbours and snapshot sharing, and rebuild a 4 KiB directory-entry leaf (`old.bin` + `new.bin`). | Never |
| `bin/compare_files.py` | Sample backed-up file contents from a raw device against live files on the Mac to check for silent data corruption (APFS does not checksum file data). | Never |
| `bin/write1.pl` | Replace one 4 KiB block on a raw device only if its current bytes match `old.bin`, then verify 16 neighbouring blocks are untouched and read back `new.bin`. | 1 block (after exact pre-check) |
| `bin/guest_repair.sh` | Wrapper to run inside a disposable macOS VM: write-attach, call `write1.pl`, detach, re-attach read-only, verify readback, and start `fsck_apfs -n`. | Via `write1.pl` |
| `tests/selftest.py` | End-to-end self-test on APFS clones of a small undamaged raw APFS image (verifies 1 valid rebuild and 3 refusals without touching the source image). | Clones in `/tmp` only |

## Workflow

```
1. Copy bundle (reflink on NAS / full copy) - NEVER touch the original
       │
       ▼
2. hdiutil attach -readonly -nomount COPY.sparsebundle
       │
       ▼
3. apfsnode.py inspect /dev/rdiskNsM 0xOID
   (confirm SHAPE: directory-entry leaf, check neighbours & dates)
       │
       ▼
4. compare_files.py /dev/rdiskNsM SNAPSHOT_XID LO_INO HI_INO
   (sample file contents against live Mac)
       │
       ▼
5. apfsnode.py rebuild /dev/rdiskNsM 0xOID ./out --entries N
   (writes ./out/old.bin and ./out/new.bin; prints container BLOCK)
       │
       ▼
6. Detach on host; run guest_repair.sh inside a disposable macOS VM
   (write1.pl refuses unless the exact 4 KiB at BLOCK match old.bin)
       │
       ▼
7. Verify read-only: fsck_apfs -n -S -c (fast), then fsck_apfs -n -c (all snapshots),
   kernel lookup in repaired folder, tmutil restore, and a test backup on a second copy
```

## Safety rules

1. **Always work on a copy.** Never write to the original sparsebundle or disk.
2. **Stop Time Machine first:** `sudo tmutil disable && tmutil stopbackup` (`disable` alone does not stop an active backup).
3. **Never run `tmutil verifybackups` on a suspect bundle:** `backupd` can delete a disk image that fails verification and prompt to start a new backup history.
4. **Never attach an edited image on your host Mac:** a malformed APFS node can panic the kernel. Attach and verify edited copies inside a disposable macOS VM (for example, via Tart).
5. **Check file contents:** APFS does not checksum file data, so a clean `fsck_apfs` only proves filesystem metadata integrity.

## Usage

Requires Python 3 (stdlib only) and Perl (macOS built-in).

### 1. Inspect the damaged node

From your `fsck_apfs -n` log, note the failing hex oid (`invalid o_cksum`) and the `bt_key_count` shortfall (`expected - actual`). Attach the **copy** read-only without mounting:

```sh
hdiutil attach -readonly -nomount /path/to/copy.sparsebundle
# Use the Apple_APFS container partition (EF57347C-...) as /dev/rdiskNsM
python3 -I bin/apfsnode.py inspect /dev/rdiskNsM 0x1165657
```

For a raw disk image file with a GPT partition table, pass `--offset BYTES` pointing to the APFS container start (`NXSB`).

### 2. Sample file data against the host Mac

```sh
python3 -I bin/compare_files.py /dev/rdiskNsM SNAPSHOT_XID LO_INODE HI_INODE 400
```

Center `[LO_INODE, HI_INODE]` on the damaged folder's inode. SQLite `-shm` mismatches are normal because they mutate without changing `mtime`.

### 3. Build the replacement block

```sh
python3 -I bin/apfsnode.py rebuild /dev/rdiskNsM 0x1165657 ./repair-out --entries 1
```

If the missing file's inode falls outside the default `--span 5000` window around the folder inode (and was not found in recent snapshots), increase `--span` or pass `--full`.

`rebuild` writes `./repair-out/old.bin` (undo copy) and `./repair-out/new.bin` (checksummed replacement) and prints `BLOCK <pa> (container block)`. Only `date_added` is guessed (copied from sibling entries in the same folder).

### 4. Write one block in a disposable macOS VM and verify

Detach the copy on the host, expose the copy directory and `./repair-out` (containing `guest_repair.sh`, `write1.pl`, `old.bin`, `new.bin`) to a disposable macOS guest, and run inside the guest as root:

```sh
sudo /bin/bash guest_repair.sh /path/to/copy.sparsebundle WHOLE_DISK_BLOCK old.bin new.bin
```

`write1.pl` operates on the raw whole-disk device (`WHOLE_DISK_BLOCK = container_block + apfs_partition_start_block`) and immediately aborts with `REFUSED` if the 4,096 bytes at that offset do not match `old.bin` byte-for-byte.

### Fast vs. full verification tips

- Run `fsck_apfs -n -S -c /dev/rdiskNsM` first to check the container, space manager, object map, live fsroot, extent ref tree, and allocated space in minutes before running a multi-hour full snapshot walk (`fsck_apfs -n -c`).
- `fsck_apfs` sizes its internal b-tree cache from guest RAM (`hw.memsize`). On a 64 GB macOS VM reading a multi-TB sparsebundle over VirtioFS, cap guest vnodes first (`sudo sysctl -w kern.maxvnodes=12000`) so the host virtualization service does not hit its 32,768 open file descriptor limit (`EMFILE`).
- Pass requires **both** exit code `0` and zero lines matching `warning|error|invalid|corrupt`.

## Self-test

Run against any small undamaged raw APFS image (requires at least one pure directory-entry leaf and one mixed leaf):

```sh
python3 -I tests/selftest.py /path/to/small-apfs.raw [--offset BYTES]
```

## License

MIT
