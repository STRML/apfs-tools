# Feasibility, risk, and effort assessment

**Verdict:** Editing an APFS Time Machine snapshot offline to remove a single file is technically feasible if two conditions hold: the APFS volume inside the sparsebundle is unencrypted (`APFS_FS_UNENCRYPTED`), and macOS `fsck_apfs` accepts backdated-XID, fresh-OID snapshot B-trees. No public tool we found (searched 2026-11-30) edits file contents inside an existing APFS snapshot; the closest, `go-apfs-v3` and `apfs-explorer`, delete whole snapshots and rewrite the surviving snapshot metadata. So the right move is a 2-4 hour Phase 0 spike on a 100 MiB fixture before committing to a full writer.

See [DESIGN-PROMPT.md](DESIGN-PROMPT.md) for the target requirements and [README.md](README.md) for the repo overview.

## Why this is hard

Three storage layers sit between the NAS disk and a file inside a Time Machine snapshot:

```text
Synology btrfs (reflink copy)
  `-- encrypted .sparsebundle (AES-256, 64 MiB bands, 16 TB logical)
        `-- APFS container (CAB + CIB Space Manager, circular checkpoint ring)
              `-- volume superblock + OMAP (oid, xid) -> paddr
                    |-- S5  (xid=500): file born      [extentref: NEW +1]
                    |-- S6..S12:       file unchanged [extentref: no entry]
                    `-- S13 (xid=900): file replaced  [extentref: UPDATE -1]
```

Two properties of APFS make retroactive editing much trickier than a normal filesystem delete:

1. Multi-version OMAP lookup rules: snapshot `S_k` at transaction `x_k` resolves virtual OID `V` to the OMAP entry with the largest `ok_xid <= x_k`. `fsck_apfs` checks `obj.o_xid == ok_xid <= x_k` down every path from `S_k`'s frozen superblock (`sblock_oid`).
2. Delta extent reference trees: each snapshot's `extentref_tree_oid` stores only refcount deltas since the previous snapshot, not a full table of every live extent.

## Six technical traps

### 1. The retroactive `o_xid` / OMAP paradox
You cannot write a replacement snapshot B-tree node with the live container's new `nx_next_xid` because `fsck_apfs` rejects snapshot nodes newer than the snapshot's `xid`. You also cannot overwrite a shared virtual OID at `x_k` without changing what `S_{k+1}` resolves, unless you insert guarding entries at later boundaries.

The cleanest candidate design allocates fresh virtual OIDs for rewritten nodes in each affected snapshot, stamps them with backdated `o_xid = x_k`, bubbles copy-on-write copies up to each snapshot's frozen `apfs_root_tree_oid`, and rewrites that snapshot's physical `sblock_oid`. That leaves untouched snapshots and the live volume completely alone. Phase 0 tested this on macOS 27.2: `fsck_apfs` and the kernel accept it on two-snapshot images if each fresh OID gets a deleted marker (`ov_size` 4096) at the next view. Without the marker, `fsck_apfs` passes and later snapshot deletion leaves orphan omap mappings. Views that share a replaced node, live included, must also move off it in the same transaction, or the next backup orphans it.

### 2. Delta `extentref_tree` birth-to-death cancellation
In the diagram above, an extent created in `S5`, unchanged through `S12`, and replaced before `S13` has `+1` in `S5`, nothing in `S6..S12`, and `-1` in `S13`. Removing the file across `S5..S12` requires canceling both the birth entry in `S5` and the death delta in `S13`. Leaving the `-1` in `S13` causes a refcount underflow.

Punching a hole in the middle of a snapshot chain (for example, deleting from `S7` only while keeping `S6` and `S8`) is far harder because it splits one lifetime into two. Restricting V1 to full-lifetime removal of every snapshot holding a given version cuts this complexity sharply.

### 3. Hidden `fsck_apfs` invariants
Deleting inode, directory entry, xattr, and file-extent records is not enough to pass `fsck_apfs`. Four more structures must stay consistent:

| Structure | Why `fsck_apfs` cares |
|---|---|
| `j_dir_stats_val_t` (`APFS_INODE_MAINTAIN_DIR_STATS`) | Modern macOS Time Machine volumes track recursive child counts and byte totals up to root; deleting a 38 GiB file must update `nchildren` and dir-stats on every ancestor |
| `j_dstream_id_val_t` and `j_sibling_*` | File extents are keyed by `private_id`, which can diverge from `inode_id` on clones; hard links share an inode. Check both before freeing any block |
| Frozen `apfs_superblock_t` counters and `apfs_snap_meta_ext_obj_id` | Each modified snapshot's superblock holds `apfs_fs_alloc_count`, `apfs_num_files`, `apfs_total_blocks_alloced/freed`, plus post-2020 extended snapshot metadata |
| 16 TB Space Manager CABs | A 16 TB container holds ~4 billion 4 KiB blocks and uses Chunk Address Blocks (CABs) above its CIBs, plus `sm_ip_bm` and `spaceman_free_queue_t`. Small (<200 GB) fixtures never create CABs, so test against a local sparse 16 TB `.sparseimage` (~20 MB on disk) |

### 4. Sparsebundle encryption vs APFS native encryption
`hdiutil attach -nomount` decrypts AES-256 sparsebundle bands and exposes `/dev/rdiskN`. If the APFS volume inside the sparsebundle is also APFS-encrypted (`APFS_FS_UNENCRYPTED` unset), `/dev/rdiskN` still holds ciphertext blocks and edits require APFS keybag/VEK decryption plus `j_crypto_val_t` refcount updates. Checked 2026-11-30 on the target image, attached read-only: `diskutil apfs list` reports `FileVault: No`, role Backup, case-sensitive, 16.0 TB container. The Phase 0 parser still has to confirm `APFS_FS_UNENCRYPTED` in the volume superblock.

### 5. NAS space reclamation (`hdiutil compact` and 64 MiB bands)
Freeing 532.5 GiB inside APFS's Space Manager increases free space inside the container (delaying future sparsebundle growth), but it does not shrink the `.sparsebundle` on the NAS until `hdiutil compact` runs. `hdiutil compact` can only delete whole 64 MiB bands that become 100% free. If small files share bands with the deleted VM disk extents, physical NAS savings will be lower than 532.5 GiB. Milestone 1 (read-only) must compute exact whole-band reclamation before any write runs.

### 6. Dormant reaper bugs and validator limits
`apfsprogs` (`apfsck`) is Linux-only and lags modern macOS APFS extensions; treat it as readable reference source, not as the validator. Even macOS `/sbin/fsck_apfs -n` is necessary but not sufficient: a subtle `extentref` bug can pass `fsck_apfs -n` today and panic or corrupt the volume months later when Time Machine thins an old snapshot and invokes the kernel APFS reaper. Every test run must also execute `diskutil apfs deleteSnapshot` across edited snapshots (oldest-first, middle-first, newest-first), run `fsck_apfs -n` after each deletion, and complete a fresh incremental Time Machine backup on top.

## Scope split: V1 vs V2

| Dimension | V1 (recommended) | V2 (deferred) |
|---|---|---|
| Target | Single regular file | Recursive directories |
| Snapshot selection | Full lifetime of each version (all snapshots holding it) | Arbitrary snapshot subset |
| Encryption | Encrypted sparsebundle + unencrypted APFS volume | APFS native volume encryption (VEK / `j_crypto_val_t`) |
| Special files | Skip or abort on shared clones, hard links, DECMPFS | Full clone-split, hard-link, and DECMPFS support |
| Language | Rust (`PAddr`/`Oid`/`Xid`/`BlockNum` newtypes, fast 6 TB traversal) | Same |

## Effort estimates

### Audit of human engineer-week estimates

| Component | Original estimate | Revised assessment |
|---|---|---|
| Read-only parser | 2-3 eng-weeks | **1-2 eng-weeks** when scoped to the needed APFS structures |
| Validated writer | 6-10 eng-weeks | **4-6 eng-weeks** for V1; **8-12+ eng-weeks** if adding APFS native encryption, subset pruning, and folders |
| Time Machine validation | 2-3 eng-weeks | **2-3 eng-weeks** (reaper tests, 6 TB SMB I/O, undocumented macOS quirks) |

### Agent-assisted / swarm wall-clock estimates (V1, unencrypted APFS)

| Phase | Deliverable | Wall-clock estimate |
|---|---|---|
| **Phase 0: Feasibility spike** | Encryption check on real image + 100 MiB macOS fixture edit passing `fsck_apfs -n` and `deleteSnapshot` | 2-4 hours |
| **Phase 1: Design doc** | `docs/design.md` verified against fixture hex dumps + independent verifier pass | 3-5 hours |
| **Phase 2: Read-only CLI (M1)** | Rust analyzer reporting touched snapshots, nodes, extents, clone conflicts, and reclaimable 64 MiB bands | 4-8 hours |
| **Phase 3: Dry-run & CoW writer (M2)** | B-tree deletion/rebalance, OMAP, `DIR_STATS`, delta `extentref`, CAB/CIB spaceman, Fletcher-64, undo journal, `fsck_apfs` + reaper + 16 TB sparse fixture suite | 1.5-3 days |
| **Phase 4: TM & real-copy run (M3)** | Local TM sparsebundle test (browse, restore, incremental backup, compact), then NAS btrfs reflink copy | 0.5-1.5 days (SMB I/O bound) |
| **Full `fsck_apfs -n`** | Reads all 65 snapshots over SMB; needed after edits and each test deletion | 17.2 h measured 2026-11-30 (61,871 s, Wi-Fi, other load on the Mac and NAS for part of it). An upper bound for this setup |
| **Total** | **Spike -> validated run on reflink copy** | **~3-5 days** |

If Phase 0 reveals APFS native encryption inside the sparsebundle, add **+2-4 days** (or pivot out of direct binary editing).

## Risk matrix

| Risk | Likelihood | Impact | Gate / mitigation |
|---|---|---|---|
| Undocumented macOS `fsck_apfs` invariant rejects retroactive snapshot edits | Medium-High | **Project blocker** | Phase 0 spike proves the exact edit pattern on a 100 MiB fixture in 2-4 hours |
| APFS native encryption inside the sparsebundle | Low (`FileVault: No`, 2026-11-30) | **High (+2-4 days or stop)** | `diskutil apfs list` done; parser confirms the superblock flag in Phase 0 |
| Dormant `extentref` bug fails later during Time Machine thinning | Medium | **Critical (future backup loss)** | Mandatory reaper torture test (`deleteSnapshot` in all orders + `fsck_apfs -n` + new incremental TM backup) |
| 16 TB CAB / multi-level B-tree / SMB drop bugs unseen on small fixtures | Medium | **High** | Sparse 16 TB `.sparseimage` fixture; non-destructive CoW commits + local undo log; abort if `nx_reaper_oid` is active |
| 64 MiB band fragmentation limits NAS space reclaimed by `hdiutil compact` | Medium-High | **Medium** | Milestone 1 read-only analyzer reports exact whole-band reclamation before any write |
| Stale `backup_manifest.plist` or snapshot xattrs confuse Time Machine | Low-Medium | **Low-Medium** | Test empirically on a local TM sparsebundle fixture in Phase 0/1 |

## Go / No-Go gates

1. Gate 0 (**passed 2026-11-30** on small `asr` fixtures, see [spike/phase0](spike/phase0/README.md)): stop and re-evaluate if (a) the APFS volume is natively encrypted and VEK support isn't worth the extra scope, or (b) the 100 MiB fixture edit cannot pass both `fsck_apfs -n` and `diskutil apfs deleteSnapshot`.
2. Gate 1 (after `docs/design.md`): reviewer approves exact struct layouts, OMAP/XID strategy, delta `extentref` algorithm, and failure matrix before any disk-writing code is written.
3. Gate 1b (**passed 2026-11-30** at small scale, see [spike/phase0](spike/phase0/README.md)): remove a file from a small real Time Machine backup (Backup-role volume) in a disposable guest, then browse, restore, run the next incremental backup and thin a snapshot. Gate 0 does not cover this: its fixtures are `asr` snapshots on a no-role volume.
4. Gate 1c (before the production writer): time one full `fsck_apfs -n`, snapshots included, on the NAS reflink copy. Skipping snapshots (`-S`) would skip what we edit. Re-plan Phase 4 from the measured time. **Timed 2026-11-30, and the unedited copy fails:** 17.2 h, exit 8, "found to be corrupt and cannot be repaired". See [docs/design.md](docs/design.md#the-real-volume-is-already-damaged). No writer run until the baseline question there is settled.
5. Gate 1d (before the production writer): run the cycle on an encrypted sparsebundle on an SMB share, including Time Machine's own backup verification. A failed verification can make macOS ask to start a new backup and lose the history. The Gate 1b disk was attached directly, so it does not cover this. **Passed 2026-11-30 at small scale**, on a 100 GB container in an encrypted bundle that a macOS guest served to itself over SMB. Not covered: the Synology server, 64 MiB bands, `hdiutil compact`, and a connection drop during the write.
6. Gate 2 (after Milestone 1 read-only scan of the real reflink copy): check the reported reclaimable 64 MiB bands and clone-conflict count to confirm the actual NAS space win justifies running the writer.
