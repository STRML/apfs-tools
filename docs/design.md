# Design: remove one file from APFS Time Machine snapshots

**Status: draft. Approve the read-only analyzer (milestones 1 and 2) only.** The writer sections list open items that block writer approval.

The edit works on small images (see [spike/phase0](../spike/phase0/README.md)). It has not been tried at 16 TB, with 64 backups, or on a network sparsebundle. The spike's commit path issues plain writes with no flush, so nothing here proves crash safety.

Each claim carries one of these marks:

- **[V]** verified in Phase 0 on macOS 27.2
- **[E]** read from an Apple-written image; the output is in [spike/phase0/evidence.txt](../spike/phase0/evidence.txt)
- **[A]** assumed; a test listed below must confirm it before code relies on it

## Decisions for the owner

| # | Decision | Recommendation |
|---|---|---|
| 1 | Approve milestones 1 and 2, which write nothing | Yes |
| 2 | Leave `backup_manifest.plist` and snapshot xattrs stale | Yes. Phase 0 left them stale, and `tmutil` listed, restored and backed up without error **[V]** |
| 3 | Require the file to be removed from the live volume too | Yes for V1. Without it the newest version stays allocated **[V]**. Removing it passes the full cycle, including the fill test **[V]** |
| 4 | License | MIT, because the delta algorithm comes from go-apfs-v3 (MIT). Copy nothing from apfs-explorer (GPL-3.0) or apfs-rescue (GPL-2.0) |

## Target

| Property | Value | Evidence |
|---|---|---|
| Container | 16.0 TB, 6.0 TB used, whole image disk, no partition map | `diskutil apfs list`, 2026-11-30 |
| Volume | Role Backup, case-sensitive, not sealed, `FileVault: No` | same |
| Superblock flags | `fs_flags` 0x1 (`APFS_FS_UNENCRYPTED`), compat 0x2, rocompat 0, incompat 0x8, role 0x180 | read from the copy, 2026-11-30 **[E]** |
| Snapshots | 65 (earlier notes said 64) | same |
| Volume omap | 12,497,666 mappings in 167,917 nodes, 4 levels | same; about 640 MiB of nodes, and about 48 GiB of objects if every mapping is a live 4 KiB block |
| Live files | 3,676,071 | same |
| Target file | 31 versions across 57 of 65 backups. Logical total 532.48 GiB, but versions share extents, so removing all of them frees **452.26 GiB** of distinct blocks, and 6,800 whole 64 MiB bands (425.0 GiB). Live holds none of it. Found under `Data/` in 53 backups and `Macintosh HD - Data/` in 4: the volume folder was renamed, so the tool takes both paths | analyzer on the copy matches [DESIGN-PROMPT.md](../DESIGN-PROMPT.md) on backups and versions **[E]** |

## On-disk model

| Structure | What the design relies on | Mark |
|---|---|---|
| Object map (omap) | A view at xid `x` resolves an OID to its entry with the largest `ok_xid <= x` | **[V]** edited images resolve this way in the kernel |
| `o_xid` | Equals `ok_xid` for every mapping: 382 of 382 on the Time Machine image, 22 of 22 on the `asr` image. `fsck_apfs` rejects a later value: `invalid o_xid (0x13, expected 0x10)` | **[E]** **[V]** |
| Deleted marker | Flag `0x1` and `ov_size` 4096 in 9 of 9 markers. `ov_paddr` is nonzero in all 9 and matches the previous version's address in none, so it is stale | **[E]** |
| Our marker | `ov_size` 0 is rejected with `invalid ov_size (0)`, seen in the first guest run. `ov_size` 4096 with `ov_paddr` 0 is accepted | **[V]** |
| Frozen superblock | Physical object named by `sblock_oid` in `j_snap_metadata_val_t` (offset 8). The extentref tree is named by the same record at offset 0. In the frozen superblock, offsets 144 (extentref) and 152 (snapshot metadata) are 0 in 6 of 6 | **[E]** |
| Frozen `apfs_fs_alloc_count` | Phase 0 left it unchanged in snapshots | **[V]** accepted |
| Extentref tree | A per-snapshot delta: `NEW` records and `UPDATE` counts. The first snapshot has 820 records, later ones 60, 15 and 16 | **[E]** |
| Extentref tree transaction | A snapshot's extentref nodes can be newer than the snapshot: in the second-oldest backup (xid 19188) the root is at xid 21659, with a valid checksum. Bound them by the container's xid | **[E]** |
| `UPDATE` owner | Must be `INVALID` (all ones), per go-apfs-v3's comment | **[A]** |
| Node sharing | 286 to 305 of about 310 nodes per view are shared with another view | **[E]** |
| Directory statistics | No `DIR_STATS` records or `MAINTAIN_DIR_STATS` inodes on the Time Machine fixture. Unknown on the target | **[E]** fixture, **[A]** target |
| Snapshot COW exemption | Inode flag `0x400000` appears on at least 18 inodes that share one parent, likely Spotlight's store, and not on `vm.hds` (`0x8040`, `0x8440`). Exempt data may be written in place, so refuse an exempt target | **[E]** |
| `WAS_EVER_CLONED` | Flag `0x400` is set on two of the three `vm.hds` inodes, and the ownership check passed when all three were removed. Judge sharing by reference counts, not flags | **[E]** |
| Reaper | `nx_reaper_oid` is 1025 on idle images, so a nonzero value does not mean a job is running. Read the reaper's list | **[E]** |

## Two invariants Phase 0 found

Both defects below passed `fsck_apfs -n` immediately after the edit. They appeared only after a later kernel operation.

1. **Mark every fresh OID as deleted at the next view.** Without the marker, `deleteSnapshot` leaves orphan omap mappings **[V]**.
2. **Move every view off a replaced node in one transaction, live included.** A view left behind makes the kernel keep the old version for a snapshot that no longer uses it. The next backup then orphans it **[V]**.

```text
          before                           after
S_k  ──┐                          S_k  ──▶ fresh OID, o_xid = x_k
       ├──▶ node N (oid, x)                (deleted marker at next view)
live ──┘                          live ──▶ same OID, o_xid = new transaction
                                  N's mapping dropped, block queued for release
```

## Algorithm

All steps run in one new transaction, `x_new`, on a copy. Nothing the previous checkpoint references is overwritten.

1. **Admit.** Refuse the image unless every gate in the failure matrix passes.
2. **Find.** For each snapshot and live, resolve the path to its inode, private stream ID, and file extents. Refuse hard links, shared streams, stream-backed xattrs, compressed files, and any extent shared with a non-target file. Sharing between versions of the target is expected.
3. **Plan the tree edits.** In each affected view, delete the inode, directory entry, xattr, dstream and extent records. Decrement the parent's `nchildren` and the frozen `apfs_num_files`. Rebalance when a node underflows. If the target uses `DIR_STATS`, update every ancestor.
4. **Close over sharing.** For each node to be replaced, including one merged away by rebalancing, find the views that use its block. Resolve its OID at each view's xid, then confirm reachability by walking that view from its root along the node's first key. An OID that resolves to the same block but is not reached is a stale mapping; report it and stop. Rewrite the path in every view that does reach it. Repeat until nothing changes.
5. **Write snapshot paths.** Give each rewritten node a fresh OID with `o_xid = ok_xid = x_k`, add its deleted marker at the next view, and write a new frozen superblock at the same `o_xid` with the new root OID. Live keeps its OIDs and uses `o_xid = x_new`.
6. **Drop replaced mappings.** Remove an omap entry that no view uses. If an older entry for that OID would become visible, replace the entry with a deleted marker. If Apple's deleted marker follows the dropped entry and nothing precedes it, leave the marker. The Time Machine fixture contains this case (OIDs 1371, 1419 and 1460), and the edited disk passed every gate step with the three markers left behind **[V]** at that scale.
7. **Rebase extentrefs.** For each target range, compute the per-view count before and after, then re-encode that range's delta from the first affected snapshot through live. Splitting a record keeps the original owner boundaries. The spike re-derives whole trees instead, so this step is new code and its oracle is the spike.
8. **Queue freed blocks.** Add freed data and metadata to the main free queue at `x_new`. Their bitmap bits stay set, so nothing can reuse them while the previous checkpoint needs them. Refuse before writing if the queue, the internal pool, or the checkpoint ring cannot hold the result.
9. **Allocate and update the space manager.** Allocate new blocks only from bits that are clear in the current bitmaps and not protected by any checkpoint. Update CABs, CIBs, bitmaps, the internal pool bitmap and its ring, and both free-queue trees. Every changed block is a copy.
10. **Update the owners, bottom up.** Snapshot metadata tree, volume omap tree and `omap_phys_t`, live volume superblock, container omap entry and `omap_phys_t`. In the live superblock set root, extentref, snapshot metadata, modification time, and the counters at 88, 184, 224 and 232. Raise `nx_next_oid` and `nx_next_xid`.
11. **Commit in this order, with a device flush after each line.** Skip no flush: a reordered write can put a superblock on disk ahead of its data.
    1. New tree, map, bitmap and data blocks.
    2. Checkpoint data (space manager, free queues, reaper) and checkpoint maps.
    3. The new superblock in the descriptor ring.
    4. The copy in block 0.

    The spike writes these lines in the same order but never flushes, and nothing shows that a flush crosses `hdiutil` and SMB. **Blocks writer approval** until crash tests pass.

### What differs from the spike

The spike loads every tree into memory, which go-apfs-v3 caps at 16,000 nodes a tree and 64 MiB of bitmap.

| Spike | Production |
|---|---|
| Loads every view's whole tree | Reads only root-to-leaf paths |
| Finds sharing by comparing all node addresses | Looks up each replaced OID in each view: replaced nodes times 66 (65 snapshots and live) |
| Re-derives every extentref record | Rewrites only records that overlap target ranges |
| Accepts up to 2 TiB, no CABs | 16 TB, CABs, multi-block space manager |
| Uses go-apfs-v3's checker | Own checker. go-apfs-v3's rejects a post-backup live volume, edited or not: `inode directory-reference count` |

The path-only result must match the spike's whole-tree result on every small fixture. That differential test is the main protection against an error in step 4 or 7.

### How this compares with Apple's snapshot deletion

`deleteSnapshot` merges the dying snapshot's extentref delta into the next snapshot and frees what nothing else uses. This design keeps the snapshots and changes what they contain. Step 7 uses the same per-view count model that go-apfs-v3's `DeleteSnapshot` uses to rebase survivors.

## Failure matrix

| State or input | What the tool does | How it can fail | What the user is told |
|---|---|---|---|
| Path resolves in no view | Stops before any write | Wrong path or case | No match; nothing written |
| APFS native encryption | Refuses | Flag misread | Volume encrypted; unsupported |
| Unknown incompatible feature or other macOS version | Refuses | New feature bit | Names the bit |
| Reaper list not empty | Refuses | Job starts later; the volume is unmounted, so it cannot | Reaper job in flight |
| Volume mounted, or Time Machine on | Refuses | Mounted after the check | Names the mount; rechecked before commit |
| Writing to a path that is the live backup | Refuses unless the image's marker file matches the copy | Copy has the same name | Names the required marker |
| Hard link, clone, compressed, or stream xattr | Refuses the file | Missed sharing | Names inode and view |
| `DIR_STATS` present | Refuses until step 3 supports it | Wrong ancestor totals | Names the directory |
| Extentref count would go below zero | Aborts before commit | Delta misread | Range, view, both counts |
| Snapshot metadata unparseable | Refuses | Newer layout | Record key in hex |
| Checksum mismatch on read | Aborts | Disk or SMB fault | Block address |
| SMB drop before the commit write | Old checkpoint stays valid | New blocks are unreferenced | Not committed; old state intact |
| SMB drop during the checkpoint write | Old checkpoint stays valid if the new one fails its checksum **[A]** | Torn slot accepted | Run verify before any mount |
| Crash after the commit, before verify | New checkpoint is live | Fault undetected | Run verify; restore the copy if it fails |
| Undo requested | Restores saved blocks, refuses if any block changed since | Image mounted in between | Make a new copy instead |
| Free space too low for copy-on-write | Refuses before writing | Miscounted | Blocks needed and free |
| Checkpoint ring too full to write without reusing the old checkpoint | Refuses before writing | Miscounted ring | Blocks needed and free |
| Free queue or internal pool full | Refuses before writing | Undetected growth | Entry counts |
| Block 0 torn | Descriptor ring still holds the superblock **[A]** | Mount reads block 0 first | Verify output |
| Object-map snapshot flagged pending delete or revert | Refuses | Flag unread | Snapshot xid and flags |
| Target path is a directory, or a different file in some views | Refuses | Wrong inode removed | View and inode |
| Target inode COW-exempt | Refuses | Data written in place | Inode and flags |
| Network verification fails after the edit | Stops; the original is untouched | Time Machine offers a new backup | Restore from the original |
| Interrupted run leaves a journal | Refuses to start | Stale journal | Journal path and its transaction |
| `fsck_apfs` passes but a later kernel operation breaks | Torture test catches it on the copy | Case not covered | Test name and fsck lines |

The undo journal is a convenience. **The recovery plan is to discard the reflink copy and make a new one.**

## Validation

Every row runs in a disposable macOS guest, and every script asserts and exits with a verdict. `refcheck.py` checks ownership only and passes known-bad images. File hashes do not cover xattrs or `nchildren`, so compare records too, as the spike's `ViewRecords` does. A pass needs exit 0, no warnings, and every snapshot listed as checked.

| Fixture | Purpose | Status |
|---|---|---|
| `asr` two-snapshot images, two name policies | Edit, mount, delete both orders | done **[V]** |
| Time Machine disk, 4 backups | Restore, back up, thin middle and oldest | done **[V]** |
| Same, file removed from live too, then 20 GB fill and rehash | Full lifetime, early frees | done **[V]** |
| Time Machine disk, 12 or more backups with sharing runs | Closure across many views | to do |
| Clones, hard links, sparse, multi-extent, compressed, `DIR_STATS` | Refusals and edits | to do |
| A fragmented file of 8,000 or more extents, versions sharing blocks, thousands of marker cases | Whole-leaf removal, step 6 at scale | to do |
| Sparse 16 TB image | CABs, multi-block space manager | to do |
| Encrypted sparsebundle on SMB, 64 MiB bands | Attach, commit, `hdiutil compact`, then Time Machine's own verification (Gate 1d) | passed on macOS SMB with 8 MiB bands; Synology, 64 MiB bands and `compact` to do |
| Reordered and torn writes, not only prefixes of the write order | Crash safety | to do |
| Crash injection after every write in step 10 | Old or new state, never a mix | to do |

Negative controls must fail: future `o_xid`, missing deleted markers, and sharing closure switched off. The last two are caught only after a snapshot deletion or a new backup, so those steps are mandatory in every run.

Checks on each edited image: `fsck_apfs -n`; SHA-256 of every other file in every snapshot; a Time Machine restore; a new backup; thinning in three orders with `fsck_apfs -n` after each; block ownership by an independent checker.

## Milestones

| Milestone | Done when | Writes | Estimate |
|---|---|---|---|
| 1. Analyzer | Lists versions, nodes to rewrite, sharing, clones, `DIR_STATS` and whole-band savings on the NAS copy. Matches the mount-and-stat measurement | no | 4-8 h |
| 2. Dry run | Prints every block a commit would write. Matches the spike on all small fixtures | no | not estimated |
| 3. Writer on fixtures | Every validation row passes | test images | 1.5-3 d |
| 4. Writer on the reflink copy | `fsck_apfs -n` with snapshots, then Time Machine restore and backup | the copy | one `fsck_apfs` pass took 15.9-17.2 h; the copy passes it since its repair, see "The real volume is already damaged" |

Stop after milestone 1 if the NAS saving is too small. One full `fsck_apfs -n` on the copy took 17.2 h (61,871 s) before its repair and 15.9 h (57,191 s) after it, about 10 minutes per snapshot for the middle ones and 17-68 minutes for most of the later ones. The NAS's RAID parity scrub ran from 23:00 on 2026-11-30 to 00:47 on 2026-12-01, inside the run. Snapshots 49-52 (25-42 minutes each) overlap it, but 53 and 54 (28 and 68 minutes) began after it.

Estimates come from [FEASIBILITY.md](../FEASIBILITY.md) and are unmeasured.

## Command behavior

- `analyze IMAGE PATH` is read-only.
- `plan IMAGE PATH` is the dry run. It prints each object, block address, and old and new owner, then a digest.
- `commit IMAGE PATH --plan DIGEST --commit` refuses if the image changed since that plan. There is no default write mode.

## Coverage gaps against DESIGN-PROMPT

- No Apple reference page numbers: the PDF was not read. Milestone 1 adds them, and post-2020 fields, beside each parsed structure.
- The extended snapshot metadata object (`apfs_snap_meta_ext_obj_id`) is left alone, as in the spike. Nothing has tested changing it.

## What the plan found on the real volume

Read-only run on the copy, 2026-11-30, with `fsck_apfs` reading the same NAS: 3,960 s and 52,629 blocks.

| Measure | Value |
|---|---|
| Tree nodes rewritten | 373 counted per view, 334 unique |
| Tree nodes removed whole | 6,424 counted per view, 3,180 unique |
| Views the sharing closure adds | 0 |
| File extents, all versions | 252,556 |
| Refusals for sharing (clones, hard links) | 0; every target block has reference count 1 |
| Mappings to drop that an Apple deleted marker follows, with none before | 3,281 |
| Older mappings that dropping would expose | 92 |

- **The closure is empty for this file.** Eight backups (August to November 2026) and live do not hold it, and the analyzer found no view outside the 57 that shares a replaced node.
- **Marker case at scale:** Phase 0 tested three such markers. The real file has 3,281, so a fixture needs thousands. The analyzer's new build ran on the copy on 2026-12-01 in 434 s, after `fsck_apfs` had finished and possibly with blocks still cached. All figures above are unchanged, and it reports `admitted: true` under the step 6 rule. That result covers the target file's own path only: the damaged node is outside it, so `admitted: true` does not mean the volume is sound. Build `70871ad`, which also refuses plans read from an older checkpoint, ran on the repaired copy in the guest on 2026-12-02 in 194 s. Every figure matched except `blocks_read` (52,630, one more than before), `admitted` stayed true, and `newer_checkpoint_blocks` was empty at checkpoint xid 3465164.
- **Node removal is new at this size:** about 8,100 extents per version delete thousands of whole leaves. The fixture's largest version has far fewer, so a fragmented-file fixture is required before the writer.
- **Versions share blocks** through Time Machine's own copying, 80 GiB in total. Step 2's "refuse any clone-shared extent" must mean sharing with a non-target file only.

## The real volume is already damaged

The full `fsck_apfs -n` on the unedited copy (2026-11-30 to 2026-12-01) exited 8. The only reported checksum error is one tree node:

| Fact | Value |
|---|---|
| Node | virtual OID `0x1165657`, mapped at transaction 3459126, block 498927471, one mapping |
| Views that report it | snapshots 62 to 65 and live |
| Follow-on errors | `bt_key_count` expected 25819358, actual 25819359; the live tree's record checks were skipped; allocation "could not be verified completely" |
| Content of the block | High-entropy bytes, no valid object header, same on repeated reads. The four blocks either side also have no valid header |
| Parent | `0x11650e6`, level 1, slot 41 of 59; every node above the leaves in the live tree passes its checksum |
| Key range | Entries of one temporary folder inside an interrupted backup. The count being off by one suggests the leaf held one record (inference) |
| Same block in the original bundle | Byte-identical ciphertext, band `76f4`, modified 2026-11-28 20:28:38 |

- The copy matches the original here, so neither the copying nor this project's reads caused it. Both share storage on the NAS, so this does not rule out damage on the NAS itself.
- The cause is unknown, but a write that never reached the image fits best. The damaged block sits in a run of 11 blocks (-6 to +4) with no valid header. Every block from -40 to -7 and from +5 to +7 is valid metadata from the same transaction, 3459126 (+8 to +12 are 3459127). The volume superblock at +5 is dated 2026-11-26 09:12:07 EST, so this dates the write; the band's 2026-11-28 modification time is a later write elsewhere in it. No extentref record in live or any of the 65 snapshots covers blocks -8 to +8, the bitmap marks only the damaged block as allocated, and the target file does not touch it. The other ten blocks are free, so stale contents there prove nothing by themselves.
- DSM reports the pool and all drives healthy, the share has data checksums on (Sam, from DSM), and `kern.log` and `messages` hold no checksum error in the lines Sam pasted. The btrfs scrub ran from 2026-11-26 03:59 to 07:00 and on the next two nights, ending 2026-11-27 23:56. Whether it read this block after 09:12 on the 26th is unknown. The RAID scrub that followed checks parity only.
- The Mac was awake at 09:12 (it woke at 08:59 and the power log shows no sleep before 09:27). Its persisted log has nothing on disk images or SMB for that time.
- The leaves of the live tree beyond what `fsck_apfs` read before it stopped are unchecked by this project.

Consequences:

1. A rebuild of this kind of leaf is clean on a small fixture, and `fsck_apfs -y` is not a repair there; see [spike/repair](../spike/repair/README.md). The rebuilt block was written to the copy on 2026-12-01, and the next full `fsck_apfs -n` exited 0 with no problem lines. On the repaired copy the pass rule is "`fsck_apfs` exits 0". The original is still damaged and would still fail it. Either the damage is repaired first on a copy, or the rule becomes "same errors as the unedited baseline". The second hides any new fault behind the first: `fsck_apfs` skipped checks after it, and never verified allocation.
2. Time Machine's full verification uses the same exit status. On this volume it would be expected to fail (inference, not run), and `backupd` contains `Deleting diskimage which failed backup verification`. Do not run `tmutil verifybackups` on the original.
3. A thinning that deletes the folder may reach the bad node. What Time Machine does then is unknown.

## Cutover and space

Pruning the reflink copy frees nothing on the NAS while the original exists, because the original still holds the same blocks. Any Synology snapshot of the share holds them too; whether one exists is unchecked. The roughly 530 GiB returns only when the original is deleted, which is also the fallback. Deleting the original is a one-way step that only the owner takes.

The owner decides, before milestone 4:

1. How many good backups the pruned copy must complete, and over how long, before Time Machine switches to it for good.
2. When the original is deleted, after a restore test from the copy.
3. Whether NAS snapshots of the share are removed, and when.

Time Machine keeps writing to the original until the switch, so the copy goes stale. Copy, prune and switch in one planned window, or redo the copy.

## Open questions

1. Does the target use `DIR_STATS`? The analyzer answers this.
2. Is the live copy of the file already gone or excluded?
3. How much of the 532.5 GiB lies in whole 64 MiB bands?
4. Does anything read a deleted marker's `ov_paddr`? Keep it zero, the only form tested.
5. Does the sharing closure stay small on 64 backups? The analyzer counts it before any writer work.
