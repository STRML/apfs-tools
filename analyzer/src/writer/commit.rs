use crate::container::{CheckpointEntry, Container};
use crate::disk::*;
use crate::extentref::block_count;
use crate::fs::View;
use crate::snapshot;
use crate::space::{self, Bands};
use crate::tree::{by_hash, by_journal_key, mapping, omap_header, pair_key, prefix, record_key, Node, Spec};
use crate::writer::btree::{CowTree, KeyOrder, NodeSource};
use crate::writer::extentref_edit::{plan_extentref_rebase, ExtentRebasePlan};
use crate::writer::spaceman::SpaceMutator;
use crate::writer::target::{collect_view_targets, ViewTarget};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

const UNDO_MAGIC: &[u8; 8] = b"APFSUNDO";

#[derive(Clone, Debug)]
pub struct PruneOptions {
    pub paths: Vec<String>,
    pub suffix: bool,
    pub recursive: bool,
    pub include_live: bool,
    pub band_size: u64,
    pub image_offset: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ViewSummary {
    pub name: String,
    pub xid: u64,
    pub live: bool,
    pub matched_roots: usize,
    pub deleted_records: usize,
    pub removed_files: u64,
    pub removed_dirs: u64,
    pub removed_symlinks: u64,
    pub logical_bytes: u64,
    pub fs_nodes_touched: usize,
    pub fs_nodes_removed: usize,
    pub closure_only: bool,
    pub extentref_modified: bool,
}

#[derive(Clone, Debug)]
pub struct PrunePlan {
    pub container_uuid: [u8; 16],
    pub xid: u64,
    pub checkpoint_block: u64,
    pub volume_name: String,
    pub views: Vec<ViewSummary>,
    pub total_unique_fs_nodes_replaced: usize,
    pub total_unique_fs_nodes_removed: usize,
    pub freed_data_blocks: u64,
    pub held_by_live_blocks: u64,
    pub bands: Option<Bands>,
    pub refusals: Vec<String>,
    pub digest: String,
}

impl PrunePlan {
    pub fn admitted(&self) -> bool {
        self.refusals.is_empty()
    }
}

#[derive(Clone, Debug)]
pub struct CommitReport {
    pub plan_digest: String,
    pub old_xid: u64,
    pub new_xid: u64,
    pub new_checkpoint_block: u64,
    pub snapshots_edited: usize,
    pub live_edited: bool,
    pub stage1_blocks_written: usize,
    pub freed_data_blocks: u64,
    pub allocated_main_blocks: u64,
    pub allocated_ip_blocks: u64,
    pub journal_path: Option<String>,
}

fn parse_path_parts<'a>(paths: &'a [String], suffix: bool) -> Result<Vec<Vec<&'a str>>> {
    require(!paths.is_empty(), "expected at least one target PATH")?;
    paths
        .iter()
        .map(|p| {
            let parts: Vec<&str> = p.trim_start_matches('/').split('/').collect();
            require(
                (suffix || p.starts_with('/'))
                    && parts
                        .iter()
                        .all(|seg| !seg.is_empty() && *seg != "." && *seg != ".." && !seg.contains('\0')),
                "expected valid path components without empty, dot, or dot-dot segments",
            )?;
            Ok(parts)
        })
        .collect()
}

fn read_physical_fs_node(disk: &mut Disk, address: PAddr) -> Result<Node> {
    let raw = disk.raw(address)?;
    Node::read(
        disk,
        address,
        u32le(&raw, 24) & 0xffff == 2,
        Spec {
            subtype: 14,
            storage: 0,
            fixed: None,
        },
    )
}

struct PreparedEdit {
    container: Container,
    views: Vec<View>,
    targets: Vec<ViewTarget>,
    fs_trees: Vec<CowTree>,
    rebase: ExtentRebasePlan,
    plan: PrunePlan,
}

fn prepare(path: &str, opts: &PruneOptions, writable: bool, compute_bands: bool) -> Result<PreparedEdit> {
    let part_vecs = parse_path_parts(&opts.paths, opts.suffix)?;
    let mut container = if writable {
        Container::open_rw(path)?
    } else {
        Container::open(path)?
    };
    let mut refusals = Vec::new();
    if !container.newer.is_empty() {
        refusals.push(format!(
            "container has {} newer unusable checkpoint block(s); refusing to plan/write from older checkpoint xid {}",
            container.newer.len(),
            u64le(&container.nx, 16)
        ));
    }
    require(
        container.volumes.len() == 1,
        &format!(
            "expected 1 APFS volume in container, found {}",
            container.volumes.len()
        ),
    )?;

    let volume = container.volumes[0].clone();
    let volume_name = volume.name.clone();
    let views = snapshot::views(&mut container.disk, volume)?;
    let nviews = views.len();

    // Step 2: Collect targets in every view.
    let mut targets = Vec::with_capacity(nviews);
    for view in &views {
        if view.live && !opts.include_live {
            targets.push(ViewTarget::default());
            continue;
        }
        let vt = collect_view_targets(
            &mut container.disk,
            view,
            &part_vecs,
            opts.suffix,
            opts.recursive,
        )?;
        for r in &vt.refusals {
            refusals.push(format!("{} (xid {}): {r}", view.name, view.volume.xid.0));
        }
        targets.push(vt);
    }

    if targets.iter().all(ViewTarget::is_empty) {
        return Err("no match for target path in any view".into());
    }

    // Step 7 planning (read-only): compute surgical extentref rebase & check clone sharing.
    let rebase = plan_extentref_rebase(&mut container.disk, &views, &targets)?;
    for ve in &rebase.per_view {
        refusals.extend(ve.refusals.iter().cloned());
    }

    // Step 3: Open CoW fsroot trees for all views and apply edits in-memory.
    let fs_spec = Spec {
        subtype: 14,
        storage: 0,
        fixed: None,
    };
    let mut fs_trees = Vec::with_capacity(nviews);
    for (v, view) in views.iter().enumerate() {
        let hashed = view.volume.features() & 9 != 0;
        let order = KeyOrder::Fs { hashed };
        let root_oid = Oid(u64le(&view.volume.data, 136));
        let mut src = NodeSource::Disk {
            disk: &mut container.disk,
            omap: Some(view.volume.omap),
            xid: view.volume.xid,
        };
        let mut tree = CowTree::open(&mut src, root_oid, fs_spec, order)?;

        if !targets[v].is_empty() && refusals.is_empty() {
            for (&parent_id, &dec) in &targets[v].parent_decrements {
                let pkey = record_key(parent_id, 3);
                let mut pval = tree
                    .get(&mut src, &pkey)?
                    .ok_or_else(|| format!("missing parent inode {parent_id} in view {}", view.name))?;
                require(pval.len() >= 92, "short parent inode record")?;
                let old_nchildren = u32le(&pval, 56);
                let new_nchildren = old_nchildren
                    .checked_sub(dec)
                    .ok_or_else(|| format!("parent inode {parent_id} nchildren underflow"))?;
                put_u32le(&mut pval, 56, new_nchildren);
                tree.put(&mut src, pkey.to_vec(), pval)?;
            }
            for del_key in &targets[v].deleted_keys {
                let existed = tree.delete(&mut src, del_key)?;
                require(
                    existed,
                    &format!("planned fsroot key missing in view {}", view.name),
                )?;
            }
        }
        fs_trees.push(tree);
    }

    // Step 4: Close over sharing across ALL views (snapshots + live).
    if refusals.is_empty() {
        let mut processed: BTreeSet<PAddr> = BTreeSet::new();
        loop {
            let mut pending: BTreeSet<PAddr> = BTreeSet::new();
            for t in &fs_trees {
                for a in t.affected_orig_addrs() {
                    if !processed.contains(&a) {
                        pending.insert(a);
                    }
                }
            }
            if pending.is_empty() {
                break;
            }
            for addr in pending {
                processed.insert(addr);
                let node = read_physical_fs_node(&mut container.disk, addr)?;
                let first_key = if node.count > 0 {
                    Some(node.entry(0)?.0.to_vec())
                } else {
                    None
                };
                for v in 0..nviews {
                    if fs_trees[v].affected_orig_addrs().contains(&addr) {
                        continue;
                    }
                    let view = &views[v];
                    let Some(resolved) =
                        mapping(&mut container.disk, view.volume.omap, node.oid, view.volume.xid)?
                    else {
                        continue;
                    };
                    if resolved.address()? != Some(addr) {
                        continue;
                    }
                    // Confirm reachability and dirty the path in view v's CowTree.
                    let touched = {
                        let mut src = NodeSource::Disk {
                            disk: &mut container.disk,
                            omap: Some(view.volume.omap),
                            xid: view.volume.xid,
                        };
                        fs_trees[v].touch_by_path(
                            &mut src,
                            addr,
                            node.level,
                            first_key.as_deref(),
                        )?
                    };
                    if !touched {
                        // Double-check whether the mapping is stale/unreachable.
                        let compare = if node.count != 0
                            && prefix(node.entry(0)?.0).1 == 9
                            && view.volume.features() & 9 != 0
                        {
                            by_hash
                        } else {
                            by_journal_key
                        };
                        if view
                            .tree()
                            .confirm(&mut container.disk, &node, compare)?
                            .is_none()
                        {
                            refusals.push(format!(
                                "stale omap mapping: view {} (xid {}), oid {}, block {:#x} unreachable",
                                view.name, view.volume.xid.0, node.oid.0, addr.0
                            ));
                        }
                    }
                }
            }
        }
    }

    // Summarize and compute deterministic plan digest.
    let mut unique_replaced: BTreeSet<PAddr> = BTreeSet::new();
    let mut unique_removed: BTreeSet<PAddr> = BTreeSet::new();
    let mut view_summaries = Vec::with_capacity(nviews);
    for v in 0..nviews {
        let aff = fs_trees[v].affected_orig_addrs();
        let rem = &fs_trees[v].removed_addrs;
        unique_replaced.extend(&aff);
        unique_removed.extend(rem);
        view_summaries.push(ViewSummary {
            name: views[v].name.clone(),
            xid: views[v].volume.xid.0,
            live: views[v].live,
            matched_roots: targets[v].matched_roots,
            deleted_records: targets[v].deleted_keys.len(),
            removed_files: targets[v].removed_files,
            removed_dirs: targets[v].removed_dirs,
            removed_symlinks: targets[v].removed_symlinks,
            logical_bytes: targets[v].logical_bytes,
            fs_nodes_touched: aff.len(),
            fs_nodes_removed: rem.len(),
            closure_only: targets[v].is_empty() && fs_trees[v].is_dirty(),
            extentref_modified: !rebase.per_view[v].is_empty(),
        });
    }

    let freed_data_blocks = block_count(&rebase.freed_data);
    let held_by_live_blocks = block_count(&rebase.held_by_live);

    let bands = if compute_bands && (!container.disk.device || opts.image_offset.is_some()) {
        Some(space::bands(
            &mut container.disk,
            &container.space,
            opts.band_size,
            opts.image_offset.unwrap_or(0),
            &rebase.freed_data,
        )?)
    } else {
        None
    };

    let mut container_uuid = [0u8; 16];
    container_uuid.copy_from_slice(&container.nx[72..88]);
    let cur_xid = u64le(&container.nx, 16);

    // Deterministic plan digest covers container identity, checkpoint xid & block, options,
    // every affected view/node, and every freed data range.
    let mut digest_input = Vec::new();
    digest_input.extend_from_slice(b"apfs-prune-plan-v1\0");
    digest_input.extend_from_slice(&container_uuid);
    digest_input.extend_from_slice(&cur_xid.to_le_bytes());
    digest_input.extend_from_slice(&container.checkpoint.0.to_le_bytes());
    digest_input.push(u8::from(opts.suffix));
    digest_input.push(u8::from(opts.recursive));
    digest_input.push(u8::from(opts.include_live));
    for p in &opts.paths {
        digest_input.extend_from_slice(p.as_bytes());
        digest_input.push(0);
    }
    for vs in &view_summaries {
        digest_input.extend_from_slice(&vs.xid.to_le_bytes());
        digest_input.extend_from_slice(&(vs.deleted_records as u64).to_le_bytes());
        digest_input.extend_from_slice(&vs.removed_files.to_le_bytes());
        digest_input.extend_from_slice(&vs.removed_dirs.to_le_bytes());
        digest_input.extend_from_slice(&(vs.fs_nodes_touched as u64).to_le_bytes());
        digest_input.push(u8::from(vs.extentref_modified));
    }
    for r in &rebase.freed_data {
        digest_input.extend_from_slice(&r.start.to_le_bytes());
        digest_input.extend_from_slice(&r.end.to_le_bytes());
    }
    let digest = sha256_hex(&digest_input);

    let plan = PrunePlan {
        container_uuid,
        xid: cur_xid,
        checkpoint_block: container.checkpoint.0,
        volume_name,
        views: view_summaries,
        total_unique_fs_nodes_replaced: unique_replaced.len(),
        total_unique_fs_nodes_removed: unique_removed.len(),
        freed_data_blocks,
        held_by_live_blocks,
        bands,
        refusals,
        digest,
    };

    Ok(PreparedEdit {
        container,
        views,
        targets,
        fs_trees,
        rebase,
        plan,
    })
}

/// Read-only dry run: analyze, close over sharing, rebase extentrefs in memory, compute digest.
pub fn plan_prune(image_path: &str, opts: &PruneOptions) -> Result<PrunePlan> {
    Ok(prepare(image_path, opts, false, true)?.plan)
}

/// Execute the full CoW prune transaction on `image_path` after verifying `expected_digest`.
pub fn commit_prune(
    image_path: &str,
    opts: &PruneOptions,
    expected_digest: &str,
    journal_path: Option<&str>,
) -> Result<CommitReport> {
    let mut prep = prepare(image_path, opts, true, false)?;
    if !prep.plan.admitted() {
        return Err(format!(
            "plan refused ({} refusal(s)): {}",
            prep.plan.refusals.len(),
            prep.plan.refusals.join("; ")
        ));
    }
    if prep.plan.digest != expected_digest {
        return Err(format!(
            "plan digest mismatch: expected {expected_digest}, current image produced {} (image changed since plan?)",
            prep.plan.digest
        ));
    }

    let nviews = prep.views.len();
    let live_idx = nviews - 1;
    let cur_xid = Xid(u64le(&prep.container.nx, 16));
    let new_xid = Xid(cur_xid.0 + 1);
    let mut next_oid = u64le(&prep.container.nx, 88);
    let volume_oid = prep.container.volume_oids[0];

    // Look up current live volume superblock address & xid in container OMAP before mutating.
    let old_vol_sb_map = mapping(
        &mut prep.container.disk,
        prep.container.omap_root,
        volume_oid,
        cur_xid,
    )?
    .ok_or("missing live volume superblock in container omap")?;
    let old_vol_sb_paddr = old_vol_sb_map
        .address()?
        .ok_or("deleted live volume superblock")?;
    let old_vol_sb_xid = old_vol_sb_map.xid;

    let vol_omap_hdr_paddr = PAddr(u64le(&prep.views[live_idx].volume.data, 128));
    let vol_omap_hdr_raw = omap_header(&mut prep.container.disk, vol_omap_hdr_paddr)?.to_vec();
    let vol_omap_root = PAddr(u64le(&vol_omap_hdr_raw, 48));

    let c_omap_hdr_raw =
        omap_header(&mut prep.container.disk, prep.container.omap_header_addr)?.to_vec();

    let mut space = SpaceMutator::open(
        &mut prep.container.disk,
        prep.container.space.clone(),
        &prep.container.nx,
        new_xid,
    )?;

    let mut stage1_blocks: Vec<(PAddr, Vec<u8>)> = Vec::new();
    let mut replaced_fs_blocks: BTreeSet<PAddr> = BTreeSet::new();
    let mut vmap_puts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut vmap_deletes: Vec<Vec<u8>> = Vec::new();
    let mut snap_sblock_patches: BTreeMap<Xid, PAddr> = BTreeMap::new();
    let mut snap_extref_patches: BTreeMap<Xid, PAddr> = BTreeMap::new();

    let mut vol_alloc_delta: i64 = 0;
    let mut vol_blocks_alloced: u64 = 0;
    let mut vol_blocks_freed: u64 = 0;
    let mut snapshots_edited = 0usize;

    // Step 5a: Write modified snapshot fsroot paths (fresh OIDs, backdated o_xid, deleted marker at next view).
    for v in 0..live_idx {
        if !prep.fs_trees[v].is_dirty() {
            continue;
        }
        snapshots_edited += 1;
        let snap_xid = prep.views[v].volume.xid;
        let next_view_xid = if v + 1 < live_idx {
            prep.views[v + 1].volume.xid
        } else {
            new_xid
        };
        replaced_fs_blocks.extend(&prep.fs_trees[v].removed_addrs);

        let (new_root_oid, _, flushed) = prep.fs_trees[v].flush(|_, _, _| {
            let oid = Oid(next_oid);
            next_oid += 1;
            let paddr = space.alloc_main(&mut prep.container.disk)?;
            vol_blocks_alloced += 1;
            vol_alloc_delta += 1;
            Ok((oid, paddr, snap_xid))
        })?;

        for f in flushed {
            if let Some(old_pa) = f.orig_paddr {
                replaced_fs_blocks.insert(old_pa);
            }
            stage1_blocks.push((f.new_paddr, f.bytes));

            // OMAP mapping: (new_oid, snap_xid) -> (0, 4096, new_paddr)
            let mut val = vec![0u8; 16];
            put_u32le(&mut val, 4, BLOCK as u32);
            put_u64le(&mut val, 8, f.new_paddr.0);
            vmap_puts.push((pair_key(f.new_oid.0, snap_xid.0).to_vec(), val));

            // OMAP deleted marker at next view: (new_oid, next_view_xid) -> (1, 4096, 0)
            let mut dead = vec![0u8; 16];
            put_u32le(&mut dead, 0, 1);
            put_u32le(&mut dead, 4, BLOCK as u32);
            vmap_puts.push((pair_key(f.new_oid.0, next_view_xid.0).to_vec(), dead));
        }

        // Write new frozen superblock at the same backdated snap_xid.
        let old_sb_paddr = PAddr(u64le(&prep.views[v].volume.data, 8));
        let mut frozen_sb = prep.views[v].volume.data.to_vec();
        put_u64le(&mut frozen_sb, 136, new_root_oid.0);
        sub_counter(&mut frozen_sb, 184, prep.targets[v].removed_files, "frozen num_files")?;
        sub_counter(&mut frozen_sb, 192, prep.targets[v].removed_dirs, "frozen num_dirs")?;
        sub_counter(
            &mut frozen_sb,
            200,
            prep.targets[v].removed_symlinks,
            "frozen num_symlinks",
        )?;
        sub_counter(
            &mut frozen_sb,
            208,
            prep.targets[v].removed_other,
            "frozen num_other",
        )?;
        let new_sb_paddr = space.alloc_main(&mut prep.container.disk)?;
        let frozen_type = u32le(&frozen_sb, 24);
        seal_object(&mut frozen_sb, new_sb_paddr.0, snap_xid.0, frozen_type, 0);
        stage1_blocks.push((new_sb_paddr, frozen_sb));
        space.queue_free_main(old_sb_paddr.0..old_sb_paddr.0 + 1);
        snap_sblock_patches.insert(snap_xid, new_sb_paddr);
    }

    // Step 5b: Write live fsroot tree if modified or pulled in by sharing closure.
    let live_edited = prep.fs_trees[live_idx].is_dirty();
    let mut new_live_root_oid = Oid(u64le(&prep.views[live_idx].volume.data, 136));
    if live_edited {
        replaced_fs_blocks.extend(&prep.fs_trees[live_idx].removed_addrs);
        let (root_oid, _, flushed) = prep.fs_trees[live_idx].flush(|orig_oid, _, _| {
            let oid = match orig_oid {
                Some(o) => o,
                None => {
                    let o = Oid(next_oid);
                    next_oid += 1;
                    o
                }
            };
            let paddr = space.alloc_main(&mut prep.container.disk)?;
            vol_blocks_alloced += 1;
            vol_alloc_delta += 1;
            Ok((oid, paddr, new_xid))
        })?;
        new_live_root_oid = root_oid;
        for f in flushed {
            if let Some(old_pa) = f.orig_paddr {
                replaced_fs_blocks.insert(old_pa);
            }
            stage1_blocks.push((f.new_paddr, f.bytes));
            let mut val = vec![0u8; 16];
            put_u32le(&mut val, 4, BLOCK as u32);
            put_u64le(&mut val, 8, f.new_paddr.0);
            vmap_puts.push((pair_key(f.new_oid.0, new_xid.0).to_vec(), val));
        }
    }

    // Step 6: Retire all replaced/removed fsroot blocks & update/guard their volume OMAP entries.
    for &old_addr in &replaced_fs_blocks {
        let node = read_physical_fs_node(&mut prep.container.disk, old_addr)?;
        space.queue_free_main(old_addr.0..old_addr.0 + 1);
        vol_blocks_freed += 1;
        vol_alloc_delta -= 1;

        let mut before = node.xid;
        let mut predecessor = None;
        while before.0 > 0 {
            let prev = mapping(
                &mut prep.container.disk,
                vol_omap_root,
                node.oid,
                Xid(before.0 - 1),
            )?;
            let Some(prev) = prev else { break };
            if prev.address()?.is_none_or(|a| !replaced_fs_blocks.contains(&a)) {
                predecessor = Some(prev);
                break;
            }
            before = prev.xid;
        }
        let key = pair_key(node.oid.0, node.xid.0).to_vec();
        if predecessor.is_some_and(|p| p.flags & 1 == 0) {
            let mut dead = vec![0u8; 16];
            put_u32le(&mut dead, 0, 1);
            put_u32le(&mut dead, 4, BLOCK as u32);
            vmap_puts.push((key, dead));
        } else {
            vmap_deletes.push(key);
        }
    }

    // Step 7: Apply surgical extentref B-tree updates for every affected view.
    let ext_spec = Spec {
        subtype: 15,
        storage: 0x40000000,
        fixed: None,
    };
    let mut new_live_extentref_root = prep.views[live_idx].extentref;
    for v in 0..nviews {
        let edits = &prep.rebase.per_view[v];
        if edits.is_empty() {
            continue;
        }
        let old_root = prep.views[v].extentref;
        require(
            old_root.0 != 0,
            &format!("cannot edit missing extentref tree in view {}", prep.views[v].name),
        )?;
        let mut ext_tree = {
            let mut src = NodeSource::Disk {
                disk: &mut prep.container.disk,
                omap: None,
                xid: cur_xid,
            };
            let mut t = CowTree::open(&mut src, Oid(old_root.0), ext_spec, KeyOrder::Extentref)?;
            for k in &edits.delete_keys {
                t.delete(&mut src, k)?;
            }
            for (k, val) in &edits.put_records {
                t.put(&mut src, k.clone(), val.clone())?;
            }
            t
        };

        for &rem_pa in &ext_tree.removed_addrs {
            space.queue_free_main(rem_pa.0..rem_pa.0 + 1);
            vol_blocks_freed += 1;
            vol_alloc_delta -= 1;
        }
        let (_, new_root_paddr, flushed) = ext_tree.flush(|_, _, _| {
            let paddr = space.alloc_main(&mut prep.container.disk)?;
            vol_blocks_alloced += 1;
            vol_alloc_delta += 1;
            Ok((Oid(paddr.0), paddr, new_xid))
        })?;
        for f in flushed {
            if let Some(old_pa) = f.orig_paddr {
                space.queue_free_main(old_pa.0..old_pa.0 + 1);
                vol_blocks_freed += 1;
                vol_alloc_delta -= 1;
            }
            stage1_blocks.push((f.new_paddr, f.bytes));
        }
        if v < live_idx {
            snap_extref_patches.insert(prep.views[v].volume.xid, new_root_paddr);
        } else {
            new_live_extentref_root = new_root_paddr;
        }
    }

    // Step 8: Queue freed file data blocks into SFQ_MAIN at new_xid.
    for r in &prep.rebase.freed_data {
        space.queue_free_main(r.clone());
    }
    let freed_data_blocks = block_count(&prep.rebase.freed_data);
    vol_blocks_freed += freed_data_blocks;
    vol_alloc_delta -= freed_data_blocks as i64;

    // Step 10a: Update snapshot metadata tree with new frozen superblocks & extentref roots.
    let mut new_snap_meta_root = PAddr(u64le(&prep.views[live_idx].volume.data, 152));
    if !snap_sblock_patches.is_empty() || !snap_extref_patches.is_empty() {
        let sm_spec = Spec {
            subtype: 16,
            storage: 0x40000000,
            fixed: None,
        };
        let patched_xids: BTreeSet<Xid> = snap_sblock_patches
            .keys()
            .chain(snap_extref_patches.keys())
            .copied()
            .collect();
        let mut sm_tree = {
            let mut src = NodeSource::Disk {
                disk: &mut prep.container.disk,
                omap: None,
                xid: cur_xid,
            };
            let mut t = CowTree::open(
                &mut src,
                Oid(new_snap_meta_root.0),
                sm_spec,
                KeyOrder::SnapMeta,
            )?;
            for sxid in patched_xids {
                let key = record_key(sxid.0, 1);
                let mut val = t
                    .get(&mut src, &key)?
                    .ok_or_else(|| format!("missing snapshot metadata record for xid {}", sxid.0))?;
                if let Some(&ext_pa) = snap_extref_patches.get(&sxid) {
                    put_u64le(&mut val, 0, ext_pa.0);
                }
                if let Some(&sb_pa) = snap_sblock_patches.get(&sxid) {
                    put_u64le(&mut val, 8, sb_pa.0);
                }
                t.put(&mut src, key.to_vec(), val)?;
            }
            t
        };
        for &rem_pa in &sm_tree.removed_addrs {
            space.queue_free_main(rem_pa.0..rem_pa.0 + 1);
            vol_blocks_freed += 1;
            vol_alloc_delta -= 1;
        }
        let (_, root_pa, flushed) = sm_tree.flush(|_, _, _| {
            let paddr = space.alloc_main(&mut prep.container.disk)?;
            vol_blocks_alloced += 1;
            vol_alloc_delta += 1;
            Ok((Oid(paddr.0), paddr, new_xid))
        })?;
        for f in flushed {
            if let Some(old_pa) = f.orig_paddr {
                space.queue_free_main(old_pa.0..old_pa.0 + 1);
                vol_blocks_freed += 1;
                vol_alloc_delta -= 1;
            }
            stage1_blocks.push((f.new_paddr, f.bytes));
        }
        new_snap_meta_root = root_pa;
    }

    // Step 10b: Update volume OMAP B-tree & omap_phys_t.
    let omap_spec = Spec {
        subtype: 11,
        storage: 0x40000000,
        fixed: Some((16, 16)),
    };
    let mut new_vol_omap_hdr_paddr = vol_omap_hdr_paddr;
    if !vmap_deletes.is_empty() || !vmap_puts.is_empty() {
        let mut vmap_tree = {
            let mut src = NodeSource::Disk {
                disk: &mut prep.container.disk,
                omap: None,
                xid: cur_xid,
            };
            let mut t = CowTree::open(&mut src, Oid(vol_omap_root.0), omap_spec, KeyOrder::Pair)?;
            for k in &vmap_deletes {
                t.delete(&mut src, k)?;
            }
            for (k, val) in &vmap_puts {
                t.put(&mut src, k.clone(), val.clone())?;
            }
            t
        };
        for &rem_pa in &vmap_tree.removed_addrs {
            space.queue_free_main(rem_pa.0..rem_pa.0 + 1);
            vol_blocks_freed += 1;
            vol_alloc_delta -= 1;
        }
        let (_, new_vmap_root_pa, flushed) = vmap_tree.flush(|_, _, _| {
            let paddr = space.alloc_main(&mut prep.container.disk)?;
            vol_blocks_alloced += 1;
            vol_alloc_delta += 1;
            Ok((Oid(paddr.0), paddr, new_xid))
        })?;
        for f in flushed {
            if let Some(old_pa) = f.orig_paddr {
                space.queue_free_main(old_pa.0..old_pa.0 + 1);
                vol_blocks_freed += 1;
                vol_alloc_delta -= 1;
            }
            stage1_blocks.push((f.new_paddr, f.bytes));
        }

        let mut new_hdr = vol_omap_hdr_raw;
        put_u64le(&mut new_hdr, 48, new_vmap_root_pa.0);
        let hdr_pa = space.alloc_main(&mut prep.container.disk)?;
        seal_object(&mut new_hdr, hdr_pa.0, new_xid.0, 0x4000000b, 0);
        stage1_blocks.push((hdr_pa, new_hdr));
        space.queue_free_main(vol_omap_hdr_paddr.0..vol_omap_hdr_paddr.0 + 1);
        new_vol_omap_hdr_paddr = hdr_pa;
    }

    // Step 10c: Write updated live volume superblock (`APSB`).
    let mut live_sb = prep.views[live_idx].volume.data.to_vec();
    let old_alloc = u64le(&live_sb, 88) as i64;
    let new_alloc = old_alloc + vol_alloc_delta;
    require(
        new_alloc >= 0,
        &format!("apfs_fs_alloc_count underflow ({old_alloc} + {vol_alloc_delta})"),
    )?;
    put_u64le(&mut live_sb, 88, new_alloc as u64);
    put_u64le(&mut live_sb, 128, new_vol_omap_hdr_paddr.0);
    put_u64le(&mut live_sb, 136, new_live_root_oid.0);
    put_u64le(&mut live_sb, 144, new_live_extentref_root.0);
    put_u64le(&mut live_sb, 152, new_snap_meta_root.0);
    sub_counter(&mut live_sb, 184, prep.targets[live_idx].removed_files, "live num_files")?;
    sub_counter(&mut live_sb, 192, prep.targets[live_idx].removed_dirs, "live num_dirs")?;
    sub_counter(
        &mut live_sb,
        200,
        prep.targets[live_idx].removed_symlinks,
        "live num_symlinks",
    )?;
    sub_counter(&mut live_sb, 208, prep.targets[live_idx].removed_other, "live num_other")?;
    let new_total_alloced = u64le(&live_sb, 224) + vol_blocks_alloced;
    let new_total_freed = u64le(&live_sb, 232) + vol_blocks_freed;
    put_u64le(&mut live_sb, 224, new_total_alloced);
    put_u64le(&mut live_sb, 232, new_total_freed);
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mod_ns = now_ns.max(u64le(&live_sb, 256).saturating_add(1));
    put_u64le(&mut live_sb, 256, mod_ns);

    let new_vol_sb_paddr = space.alloc_main(&mut prep.container.disk)?;
    seal_object(&mut live_sb, volume_oid.0, new_xid.0, 0x0000000d, 0);
    stage1_blocks.push((new_vol_sb_paddr, live_sb));
    space.queue_free_main(old_vol_sb_paddr.0..old_vol_sb_paddr.0 + 1);

    // Step 10d: Update container OMAP & container `omap_phys_t`.
    let mut c_omap_tree = {
        let mut src = NodeSource::Disk {
            disk: &mut prep.container.disk,
            omap: None,
            xid: cur_xid,
        };
        let mut t = CowTree::open(
            &mut src,
            Oid(prep.container.omap_root.0),
            omap_spec,
            KeyOrder::Pair,
        )?;
        t.delete(&mut src, &pair_key(volume_oid.0, old_vol_sb_xid.0))?;
        let mut val = vec![0u8; 16];
        put_u32le(&mut val, 4, BLOCK as u32);
        put_u64le(&mut val, 8, new_vol_sb_paddr.0);
        t.put(&mut src, pair_key(volume_oid.0, new_xid.0).to_vec(), val)?;
        t
    };
    for &rem_pa in &c_omap_tree.removed_addrs {
        space.queue_free_main(rem_pa.0..rem_pa.0 + 1);
    }
    let (_, new_c_omap_root_pa, flushed) = c_omap_tree.flush(|_, _, _| {
        let paddr = space.alloc_main(&mut prep.container.disk)?;
        Ok((Oid(paddr.0), paddr, new_xid))
    })?;
    for f in flushed {
        if let Some(old_pa) = f.orig_paddr {
            space.queue_free_main(old_pa.0..old_pa.0 + 1);
        }
        stage1_blocks.push((f.new_paddr, f.bytes));
    }
    let mut new_c_hdr = c_omap_hdr_raw;
    put_u64le(&mut new_c_hdr, 48, new_c_omap_root_pa.0);
    let new_c_omap_hdr_pa = space.alloc_main(&mut prep.container.disk)?;
    seal_object(&mut new_c_hdr, new_c_omap_hdr_pa.0, new_xid.0, 0x4000000b, 0);
    stage1_blocks.push((new_c_omap_hdr_pa, new_c_hdr));
    space.queue_free_main(prep.container.omap_header_addr.0..prep.container.omap_header_addr.0 + 1);

    // Step 9: Finalize Space Manager (CoW bitmaps/CIBs/CABs, IP bitmap ring, SFQ_IP & SFQ_MAIN).
    let finalized_space = space.finalize(
        &mut prep.container.disk,
        &prep.container.checkpoint_objects,
        &mut next_oid,
    )?;
    stage1_blocks.extend(finalized_space.stage1_blocks);

    // Step 10e: Assemble checkpoint data ring, checkpoint maps, and new container superblock.
    let sm_oid = Oid(u64le(&prep.container.nx, 152));
    let mut cp_objs: HashMap<Oid, Vec<u8>> = prep.container.checkpoint_objects.clone();
    cp_objs.insert(sm_oid, finalized_space.spaceman_bytes);
    for oid in &finalized_space.removed_ephemeral {
        cp_objs.remove(oid);
    }
    for (oid, bytes) in finalized_space.updated_ephemeral {
        cp_objs.insert(oid, bytes);
    }

    // Build ordered list of checkpoint entries: preserve existing (minus removed), append newly created.
    let mut new_entries: Vec<CheckpointEntry> = Vec::new();
    let mut seen_cp_oids: BTreeSet<Oid> = BTreeSet::new();
    for entry in &prep.container.checkpoint_entries {
        if entry.fs_oid == 0 && finalized_space.removed_ephemeral.contains(&entry.oid) {
            continue;
        }
        if entry.fs_oid == 0 {
            if let Some(bytes) = cp_objs.get(&entry.oid) {
                let mut e = entry.clone();
                e.o_type = u32le(bytes, 24);
                e.o_subtype = u32le(bytes, 28);
                e.size = bytes.len() as u32;
                seen_cp_oids.insert(entry.oid);
                new_entries.push(e);
            }
        } else {
            new_entries.push(entry.clone());
        }
    }
    // Append any newly allocated ephemeral free-queue nodes.
    let mut extra_oids: Vec<Oid> = cp_objs
        .keys()
        .copied()
        .filter(|oid| !seen_cp_oids.contains(oid))
        .collect();
    extra_oids.sort();
    for oid in extra_oids {
        let bytes = cp_objs.get(&oid).unwrap();
        new_entries.push(CheckpointEntry {
            o_type: u32le(bytes, 24),
            o_subtype: u32le(bytes, 28),
            size: bytes.len() as u32,
            fs_oid: 0,
            oid,
            paddr: PAddr(0),
        });
    }

    // Allocate slots in checkpoint data ring starting at old nx_xp_data_next, without overlapping previous checkpoint.
    let desc_count = u64::from(u32le(&prep.container.nx, 104) & 0x7fffffff);
    let data_count = u64::from(u32le(&prep.container.nx, 108));
    let desc_base = u64le(&prep.container.nx, 112);
    let data_base = u64le(&prep.container.nx, 120);
    let old_desc_index = u64::from(u32le(&prep.container.nx, 136));
    let old_desc_len = u64::from(u32le(&prep.container.nx, 140));
    let old_data_index = u64::from(u32le(&prep.container.nx, 144));
    let old_data_len = u64::from(u32le(&prep.container.nx, 148));

    let new_data_index = u64::from(u32le(&prep.container.nx, 132)) % data_count;
    let mut old_data_slots = BTreeSet::new();
    for i in 0..old_data_len {
        old_data_slots.insert((old_data_index + i) % data_count);
    }

    let mut stage2_data_spans: Vec<(PAddr, Vec<u8>)> = Vec::new();
    let mut data_cursor = 0u64;
    for entry in &mut new_entries {
        let span = u64::from(entry.size) / BLOCK;
        let mut slot = (new_data_index + data_cursor) % data_count;
        if slot + span > data_count {
            // Contiguous multi-block object cannot wrap mid-object: skip to ring offset 0.
            let pad = data_count - slot;
            data_cursor += pad;
            slot = 0;
        }
        require(
            data_cursor + span <= data_count,
            "checkpoint data ring too small for new checkpoint",
        )?;
        for s in slot..slot + span {
            require(
                !old_data_slots.contains(&s),
                "new checkpoint data would overwrite previous checkpoint in data ring",
            )?;
        }
        let paddr = PAddr(data_base + slot);
        entry.paddr = paddr;
        if entry.fs_oid == 0 {
            let mut bytes = cp_objs.get(&entry.oid).unwrap().clone();
            seal_object(&mut bytes, entry.oid.0, new_xid.0, entry.o_type, entry.o_subtype);
            stage2_data_spans.push((paddr, bytes));
        } else {
            // Non-zero fs_oid checkpoint object: copy verbatim from old paddr and re-stamp xid.
            let mut bytes = prep.container.disk.span(entry.paddr, span)?;
            seal_object(&mut bytes, entry.oid.0, new_xid.0, entry.o_type, entry.o_subtype);
            stage2_data_spans.push((paddr, bytes));
        }
        data_cursor += span;
    }
    let new_data_len = data_cursor;

    // Pack checkpoint_map_phys_t blocks into the descriptor ring starting at old nx_xp_desc_next.
    const MAX_CPM_PER_BLOCK: usize = (BLOCK as usize - 40) / 40;
    let map_chunks: Vec<&[CheckpointEntry]> = if new_entries.is_empty() {
        vec![&[]]
    } else {
        new_entries.chunks(MAX_CPM_PER_BLOCK).collect()
    };
    let new_desc_len = map_chunks.len() as u64 + 1;
    let new_desc_index = u64::from(u32le(&prep.container.nx, 128)) % desc_count;
    let mut old_desc_slots = BTreeSet::new();
    for i in 0..old_desc_len {
        old_desc_slots.insert((old_desc_index + i) % desc_count);
    }
    for i in 0..new_desc_len {
        let slot = (new_desc_index + i) % desc_count;
        require(
            !old_desc_slots.contains(&slot),
            "new checkpoint descriptor would overwrite previous checkpoint in descriptor ring",
        )?;
    }

    let mut stage2_map_blocks: Vec<(PAddr, Vec<u8>)> = Vec::new();
    for (i, chunk) in map_chunks.iter().enumerate() {
        let paddr = PAddr(desc_base + (new_desc_index + i as u64) % desc_count);
        let mut buf = vec![0u8; BLOCK as usize];
        let is_last = u32::from(i == map_chunks.len() - 1);
        put_u32le(&mut buf, 32, is_last);
        put_u32le(&mut buf, 36, chunk.len() as u32);
        for (j, e) in chunk.iter().enumerate() {
            let off = 40 + j * 40;
            put_u32le(&mut buf, off, e.o_type);
            put_u32le(&mut buf, off + 4, e.o_subtype);
            put_u32le(&mut buf, off + 8, e.size);
            put_u32le(&mut buf, off + 12, 0);
            put_u64le(&mut buf, off + 16, e.fs_oid);
            put_u64le(&mut buf, off + 24, e.oid.0);
            put_u64le(&mut buf, off + 32, e.paddr.0);
        }
        seal_object(&mut buf, paddr.0, new_xid.0, 0x4000000c, 0);
        stage2_map_blocks.push((paddr, buf));
    }

    let desc_sb_paddr = PAddr(desc_base + (new_desc_index + new_desc_len - 1) % desc_count);
    let mut new_nx = prep.container.nx.to_vec();
    put_u64le(&mut new_nx, 88, next_oid);
    put_u64le(&mut new_nx, 96, new_xid.0 + 1);
    put_u32le(&mut new_nx, 128, ((new_desc_index + new_desc_len) % desc_count) as u32);
    put_u32le(&mut new_nx, 132, ((new_data_index + new_data_len) % data_count) as u32);
    put_u32le(&mut new_nx, 136, new_desc_index as u32);
    put_u32le(&mut new_nx, 140, new_desc_len as u32);
    put_u32le(&mut new_nx, 144, new_data_index as u32);
    put_u32le(&mut new_nx, 148, new_data_len as u32);
    put_u64le(&mut new_nx, 160, new_c_omap_hdr_pa.0);
    seal_object(&mut new_nx, 1, new_xid.0, 0x80000001, 0);

    // Optional undo journal: capture original pre-images of every block touched in Stages 1-4.
    if let Some(jpath) = journal_path {
        let mut touched_addrs = BTreeSet::new();
        touched_addrs.insert(PAddr(0));
        touched_addrs.insert(desc_sb_paddr);
        for (pa, _) in &stage1_blocks {
            touched_addrs.insert(*pa);
        }
        for (pa, bytes) in &stage2_data_spans {
            let count = (bytes.len() / BLOCK as usize) as u64;
            for k in 0..count {
                touched_addrs.insert(PAddr(pa.0 + k));
            }
        }
        for (pa, _) in &stage2_map_blocks {
            touched_addrs.insert(*pa);
        }
        write_undo_journal(
            jpath,
            &mut prep.container.disk,
            &prep.plan.container_uuid,
            cur_xid.0,
            new_xid.0,
            &new_nx,
            &touched_addrs,
        )?;
    }

    // Step 11: 4-stage ordered flush commit.
    // Stage 1: New tree, map, bitmap, and superblock blocks in SD_MAIN & IP.
    let stage1_count = stage1_blocks.len();
    for (paddr, bytes) in stage1_blocks {
        prep.container.disk.write_block(paddr, &bytes)?;
    }
    prep.container.disk.flush()?;

    // Stage 2: Checkpoint data objects + checkpoint maps.
    for (paddr, bytes) in stage2_data_spans {
        prep.container.disk.write_span(paddr, &bytes)?;
    }
    for (paddr, bytes) in stage2_map_blocks {
        prep.container.disk.write_block(paddr, &bytes)?;
    }
    prep.container.disk.flush()?;

    // Stage 3: New container superblock in descriptor ring.
    prep.container.disk.write_block(desc_sb_paddr, &new_nx)?;
    prep.container.disk.flush()?;

    // Stage 4: Copy of new container superblock in block 0.
    prep.container.disk.write_block(PAddr(0), &new_nx)?;
    prep.container.disk.flush()?;

    Ok(CommitReport {
        plan_digest: prep.plan.digest,
        old_xid: cur_xid.0,
        new_xid: new_xid.0,
        new_checkpoint_block: desc_sb_paddr.0,
        snapshots_edited,
        live_edited,
        stage1_blocks_written: stage1_count,
        freed_data_blocks,
        allocated_main_blocks: finalized_space.allocated_main,
        allocated_ip_blocks: finalized_space.allocated_ip,
        journal_path: journal_path.map(str::to_owned),
    })
}

fn sub_counter(sb: &mut [u8], off: usize, dec: u64, label: &str) -> Result<()> {
    let old = u64le(sb, off);
    let new = old
        .checked_sub(dec)
        .ok_or_else(|| format!("{label} underflow ({old} - {dec})"))?;
    put_u64le(sb, off, new);
    Ok(())
}

fn write_undo_journal(
    path: &str,
    disk: &mut Disk,
    uuid: &[u8; 16],
    old_xid: u64,
    new_xid: u64,
    post_block0: &[u8],
    addrs: &BTreeSet<PAddr>,
) -> Result<()> {
    let mut payload = Vec::with_capacity(8 + 16 + 8 + 8 + 32 + 8 + addrs.len() * (8 + 4096));
    payload.extend_from_slice(UNDO_MAGIC);
    payload.extend_from_slice(uuid);
    payload.extend_from_slice(&old_xid.to_le_bytes());
    payload.extend_from_slice(&new_xid.to_le_bytes());
    payload.extend_from_slice(&sha256(post_block0));
    payload.extend_from_slice(&(addrs.len() as u64).to_le_bytes());
    for &pa in addrs {
        let orig = disk.raw(pa)?;
        payload.extend_from_slice(&pa.0.to_le_bytes());
        payload.extend_from_slice(&orig);
    }
    let checksum = sha256(&payload);
    let mut f = File::create(path).map_err(|e| format!("create undo journal {path}: {e}"))?;
    f.write_all(&payload)
        .and_then(|_| f.write_all(&checksum))
        .and_then(|_| sync_file(&f))
        .map_err(|e| format!("write undo journal {path}: {e}"))?;
    Ok(())
}

/// Restore original pre-commit blocks from an undo journal, refusing if the image
/// changed since the journaled commit (e.g., if the volume was mounted in between).
pub fn undo_prune(image_path: &str, journal_path: &str) -> Result<(u64, usize)> {
    let mut raw = Vec::new();
    File::open(journal_path)
        .and_then(|mut f| f.read_to_end(&mut raw))
        .map_err(|e| format!("read undo journal {journal_path}: {e}"))?;
    require(raw.len() >= 8 + 16 + 8 + 8 + 32 + 8 + 32, "truncated undo journal")?;
    let (body, mac) = raw.split_at(raw.len() - 32);
    require(&sha256(body)[..] == mac, "undo journal SHA-256 mismatch")?;
    require(&body[0..8] == UNDO_MAGIC, "invalid undo journal magic")?;

    let uuid = &body[8..24];
    let old_xid = u64le(body, 24);
    let new_xid = u64le(body, 32);
    let expected_post_b0 = &body[40..72];
    let count = u64le(body, 72) as usize;
    require(
        body.len() == 80 + count * (8 + BLOCK as usize),
        "undo journal block count mismatch",
    )?;

    let (mut disk, cur_b0) = Disk::open_rw(image_path)?;
    require(&cur_b0[72..88] == uuid, "undo journal container UUID mismatch")?;
    require(
        &sha256(&cur_b0)[..] == expected_post_b0,
        &format!(
            "refusing undo: image block 0 changed since commit xid {new_xid} (current xid {})",
            u64le(&cur_b0, 16)
        ),
    )?;

    // Restore block 0 LAST after restoring all other blocks + flushing.
    let mut block0_data: Option<Vec<u8>> = None;
    for i in 0..count {
        let off = 80 + i * (8 + BLOCK as usize);
        let pa = PAddr(u64le(body, off));
        let data = &body[off + 8..off + 8 + BLOCK as usize];
        if pa.0 == 0 {
            block0_data = Some(data.to_vec());
        } else {
            disk.write_block(pa, data)?;
        }
    }
    disk.flush()?;
    if let Some(b0) = block0_data {
        disk.write_block(PAddr(0), &b0)?;
        disk.flush()?;
    }
    Ok((old_xid, count))
}
