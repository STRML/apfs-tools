use crate::disk::*;
use crate::fs::{name_bytes, Extent, View, DIRECTORY};
use crate::names;
use crate::tree::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

const REGULAR: u16 = 0x8000;
const SYMLINK: u16 = 0xa000;
const DIR_STATS: u64 = 0x2 | 0x4;
const COW_EXEMPT: u64 = 0x400000;

/// All fsroot mutations, object counts, and physical extents to remove in one view.
#[derive(Clone, Debug, Default)]
pub struct ViewTarget {
    /// Exact fsroot B-tree keys to delete in this view.
    pub deleted_keys: BTreeSet<Vec<u8>>,
    /// Parent directory inode ID -> decrement to apply to `nchildren` (offset 56).
    pub parent_decrements: BTreeMap<u64, u32>,
    /// Superblock object counter deltas.
    pub removed_files: u64,
    pub removed_dirs: u64,
    pub removed_symlinks: u64,
    pub removed_other: u64,
    /// Distinct physical extents owned by streams deleted in this view (one entry per (stream_id, extent)).
    /// Multiple streams sharing blocks (e.g. APFS clones inside a pruned directory) intentionally produce
    /// multiple entries so extentref coverage matches the sum of removed references.
    pub extents: Vec<Extent>,
    /// Total logical size of deleted regular files + stream xattrs.
    pub logical_bytes: u64,
    /// Number of target paths matched in this view.
    pub matched_roots: usize,
    /// Any safety refusal encountered while walking this view.
    pub refusals: BTreeSet<String>,
}

impl ViewTarget {
    pub fn is_empty(&self) -> bool {
        self.matched_roots == 0
    }

    pub fn physical_blocks(&self) -> u64 {
        self.extents
            .iter()
            .filter(|e| e.paddr.0 != 0)
            .map(|e| e.length.div_ceil(BLOCK))
            .sum()
    }
}

struct DirEntry {
    inode: u64,
    key: Vec<u8>,
}

fn drec_name(key: &[u8], hashed: bool) -> Result<&str> {
    if hashed {
        require(key.len() >= 12, "short hashed directory record key")?;
        name_bytes(&key[12..], (u32le(key, 8) & 0x3ff) as usize)
    } else {
        require(key.len() >= 10, "short directory record key")?;
        name_bytes(&key[10..], u16le(key, 8) as usize)
    }
}

fn records(
    disk: &mut Disk,
    view: &View,
    id: u64,
    kind: u64,
    visit: impl FnMut(&[Node], Record<'_>) -> Result<()>,
) -> Result<()> {
    let key = record_key(id, kind);
    view.tree()
        .walk(disk, Some(KeyRange::one(&key, by_prefix)), visit)
}

fn lookup_inode(disk: &mut Disk, view: &View, id: u64) -> Result<Vec<u8>> {
    let mut found = None;
    records(disk, view, id, 3, |_, (key, val)| {
        require(
            found.is_none() && key.len() == 8 && val.len() >= 92,
            "invalid or duplicate inode record",
        )?;
        found = Some(val.to_vec());
        Ok(())
    })?;
    found.ok_or_else(|| format!("missing inode {id}"))
}

fn lookup_drec(
    disk: &mut Disk,
    view: &View,
    parent: u64,
    target_name: Option<&str>,
) -> Result<Option<DirEntry>> {
    let hashed = view.volume.features() & 9 != 0;
    let fold = view.volume.features() & 1 != 0;
    let target = target_name.map(|n| names::key(n, fold, hashed));
    let base = record_key(parent, 9);
    let mut hash_key = base.to_vec();
    let mut range = KeyRange::one(&base, by_prefix);
    if let Some(name) = target.as_ref().filter(|_| hashed) {
        hash_key.extend_from_slice(&names::hash(name).to_le_bytes());
        range = KeyRange::one(&hash_key, by_hash);
    }
    let mut result = None;
    view.tree().walk(disk, Some(range), |_, (key, val)| {
        let name = drec_name(key, hashed)?;
        require(val.len() >= 18, "short directory entry")?;
        let matches = match &target {
            Some(t) => names::key(name, fold, hashed) == *t,
            None => {
                (name.ends_with(".backup") || name.ends_with(".previous"))
                    && u16le(val, 16) & 0xf == 4
            }
        };
        if matches {
            require(result.is_none(), "ambiguous directory match")?;
            let inode = u64le(val, 0);
            require(inode > 0 && inode <= ID_MASK, "invalid directory inode")?;
            result = Some(DirEntry {
                inode,
                key: key.to_vec(),
            });
        }
        Ok(())
    })?;
    Ok(result)
}

fn list_children(disk: &mut Disk, view: &View, dir_id: u64) -> Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    records(disk, view, dir_id, 9, |_, (key, val)| {
        require(val.len() >= 18, "short directory entry")?;
        let inode = u64le(val, 0);
        require(inode > 0 && inode <= ID_MASK, "invalid child inode")?;
        out.push(DirEntry {
            inode,
            key: key.to_vec(),
        });
        Ok(())
    })?;
    Ok(out)
}

fn stream_size(mut fields: &[u8]) -> Result<Option<u64>> {
    if fields.is_empty() {
        return Ok(None);
    }
    require(fields.len() >= 4, "short inode extended fields")?;
    let n = u16le(fields, 0) as usize;
    require(4 + n * 4 <= fields.len(), "inode extended field table bounds")?;
    let (table, values) = fields.split_at(4 + n * 4);
    fields = values;
    let mut size = None;
    for entry in table[4..].chunks_exact(4) {
        let length = u16le(entry, 2) as usize;
        require(
            length.next_multiple_of(8) <= fields.len(),
            "inode extended field bounds",
        )?;
        if entry[0] == 8 {
            require(
                length == 40 && size.is_none(),
                "invalid inode data stream field",
            )?;
            size = Some(u64le(fields, 0));
        }
        fields = &fields[length.next_multiple_of(8)..];
    }
    Ok(size)
}

/// Collect all fsroot records, extents, and counter deltas for one or more target paths in `view`.
///
/// If a path resolves to a directory:
/// - when `recursive == true`, walks the entire directory subtree and collects every descendant.
/// - when `recursive == false`, records a refusal (`target is a directory; pass --recursive`).
pub fn collect_view_targets(
    disk: &mut Disk,
    view: &View,
    paths: &[Vec<&str>],
    suffix: bool,
    recursive: bool,
) -> Result<ViewTarget> {
    let mut target = ViewTarget::default();
    let mut ancestors_to_check = BTreeSet::new();
    let mut root_entries: Vec<(u64, DirEntry)> = Vec::new();
    let mut seen_root_inodes = BTreeSet::new();

    for parts in paths {
        let mut parent = 2u64;
        if suffix {
            let Some(backup_dir) = lookup_drec(disk, view, parent, None)? else {
                continue;
            };
            ancestors_to_check.insert(parent);
            parent = backup_dir.inode;
        }
        let mut cur_ancestors = vec![2u64];
        let mut current = lookup_inode(disk, view, parent)?;
        let mut matched = None;
        for (i, name) in parts.iter().enumerate() {
            if u16le(&current, 80) & 0xf000 != DIRECTORY {
                break;
            }
            let Some(entry) = lookup_drec(disk, view, parent, Some(name))? else {
                break;
            };
            if cur_ancestors.last() != Some(&parent) {
                cur_ancestors.push(parent);
            }
            if i == parts.len() - 1 {
                matched = Some((parent, entry));
                break;
            }
            parent = entry.inode;
            current = lookup_inode(disk, view, parent)?;
        }
        if let Some((p, entry)) = matched {
            if seen_root_inodes.insert(entry.inode) {
                ancestors_to_check.extend(cur_ancestors);
                root_entries.push((p, entry));
            }
        }
    }

    if root_entries.is_empty() {
        return Ok(target);
    }
    target.matched_roots = root_entries.len();

    // Check ancestors for DIR_STATS.
    for anc_id in &ancestors_to_check {
        let val = lookup_inode(disk, view, *anc_id)?;
        if u64le(&val, 48) & DIR_STATS != 0 {
            target
                .refusals
                .insert(format!("DIR_STATS ancestor inode {anc_id}"));
        }
        records(disk, view, *anc_id, 10, |_, _| {
            target
                .refusals
                .insert(format!("DIR_STATS record on ancestor inode {anc_id}"));
            Ok(())
        })?;
    }

    // BFS over every target root and (if directory & recursive) its descendants.
    // Track how many directory entries we delete per inode (for intra-subtree hard links)
    // and how many inodes reference each data stream (for intra-subtree shared dstreams).
    let mut queue: VecDeque<u64> = VecDeque::new();
    let mut visited_inodes: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
    let mut drec_count_per_inode: BTreeMap<u64, u32> = BTreeMap::new();
    let mut dstream_inodes: BTreeMap<u64, u32> = BTreeMap::new();
    let mut xattr_streams: BTreeSet<u64> = BTreeSet::new();

    for (parent_id, entry) in root_entries {
        *target.parent_decrements.entry(parent_id).or_default() += 1;
        target.deleted_keys.insert(entry.key);
        *drec_count_per_inode.entry(entry.inode).or_default() += 1;
        if !visited_inodes.contains_key(&entry.inode) {
            let raw = lookup_inode(disk, view, entry.inode)?;
            let mode = u16le(&raw, 80) & 0xf000;
            if mode == DIRECTORY && !recursive {
                target
                    .refusals
                    .insert(format!("target inode {} is a directory; pass --recursive", entry.inode));
                return Ok(target);
            }
            visited_inodes.insert(entry.inode, raw);
            queue.push_back(entry.inode);
        }
    }

    while let Some(id) = queue.pop_front() {
        let raw = visited_inodes.get(&id).unwrap().clone();
        let mode = u16le(&raw, 80) & 0xf000;
        let flags = u64le(&raw, 48);
        let private = u64le(&raw, 8);

        if flags & COW_EXEMPT != 0 {
            target
                .refusals
                .insert(format!("snapshot COW-exempt inode {id}"));
        }
        if flags & DIR_STATS != 0 {
            // Also delete any DIR_STATS record (kind 10) inside a pruned subtree;
            // ancestors were already checked above.
            records(disk, view, id, 10, |_, (key, _)| {
                target.deleted_keys.insert(key.to_vec());
                Ok(())
            })?;
        }

        // Delete the inode record itself.
        target.deleted_keys.insert(record_key(id, 3).to_vec());

        match mode {
            DIRECTORY => {
                target.removed_dirs += 1;
                let children = list_children(disk, view, id)?;
                for child in children {
                    target.deleted_keys.insert(child.key);
                    *drec_count_per_inode.entry(child.inode).or_default() += 1;
                    if !visited_inodes.contains_key(&child.inode) {
                        let child_raw = lookup_inode(disk, view, child.inode)?;
                        visited_inodes.insert(child.inode, child_raw);
                        queue.push_back(child.inode);
                    }
                }
            }
            REGULAR => {
                target.removed_files += 1;
                let compressed = u32le(&raw, 68) & 0x20 != 0;
                let stream = stream_size(&raw[92..])?;
                let size = if compressed {
                    u64le(&raw, 84)
                } else {
                    stream.unwrap_or(0)
                };
                target.logical_bytes += size;
                if stream.is_some() {
                    require(
                        private > 0 && private <= ID_MASK,
                        "invalid private stream ID",
                    )?;
                    *dstream_inodes.entry(private).or_default() += 1;
                }
            }
            SYMLINK => {
                target.removed_symlinks += 1;
                let stream = stream_size(&raw[92..])?;
                if stream.is_some() {
                    require(
                        private > 0 && private <= ID_MASK,
                        "invalid symlink private stream ID",
                    )?;
                    *dstream_inodes.entry(private).or_default() += 1;
                }
            }
            _ => {
                target.removed_other += 1;
            }
        }

        // Collect all xattrs on this inode; if stream-backed (XATTR_DATA_STREAM = 1),
        // collect the xattr's data stream too!
        records(disk, view, id, 4, |_, (key, val)| {
            require(key.len() >= 10 && val.len() >= 4, "invalid xattr record")?;
            let xflags = u16le(val, 0);
            if xflags & 1 != 0 {
                // j_xattr_dstream_t: u64 xattr_obj_id at val[4..12], followed by j_dstream_t (40 bytes)
                require(val.len() >= 52, "short stream-backed xattr record")?;
                let xobj = u64le(val, 4);
                require(xobj > 0 && xobj <= ID_MASK, "invalid xattr stream obj id")?;
                xattr_streams.insert(xobj);
            }
            target.deleted_keys.insert(key.to_vec());
            Ok(())
        })?;
    }

    // Validate hard links / sibling records for every non-directory inode.
    for (id, raw) in &visited_inodes {
        let mode = u16le(raw, 80) & 0xf000;
        if mode == DIRECTORY {
            continue;
        }
        let nlink = u32le(raw, 56);
        let removed_links = drec_count_per_inode.get(id).copied().unwrap_or(0);
        if nlink != removed_links {
            target.refusals.insert(format!(
                "hard link on inode {id} escapes target subtree (nlink={nlink}, inside={removed_links})"
            ));
            continue;
        }
        // If nlink > 1 and all links are inside the subtree, delete sibling_link (5) and sibling_map (12).
        if nlink > 1 {
            let mut sibling_ids = Vec::new();
            records(disk, view, *id, 5, |_, (key, _)| {
                require(key.len() == 16, "invalid sibling link key")?;
                sibling_ids.push(u64le(key, 8));
                target.deleted_keys.insert(key.to_vec());
                Ok(())
            })?;
            for sib in sibling_ids {
                records(disk, view, sib, 12, |_, (key, _)| {
                    target.deleted_keys.insert(key.to_vec());
                    Ok(())
                })?;
            }
        } else {
            // Double-check unexpected sibling records when nlink == 1.
            for kind in [5, 12] {
                records(disk, view, *id, kind, |_, (key, _)| {
                    target.deleted_keys.insert(key.to_vec());
                    Ok(())
                })?;
            }
        }
    }

    // Validate and collect all data streams (file streams + stream-backed xattr streams).
    let mut all_streams: BTreeMap<u64, u32> = dstream_inodes;
    for xobj in xattr_streams {
        *all_streams.entry(xobj).or_default() += 1;
    }

    let blocks = disk.blocks;
    for (stream_id, expected_refs) in all_streams {
        let mut actual_refcnt = None;
        records(disk, view, stream_id, 6, |_, (key, val)| {
            require(
                key.len() == 8 && val.len() == 4,
                "invalid data stream reference record",
            )?;
            actual_refcnt = Some(u32le(val, 0));
            target.deleted_keys.insert(key.to_vec());
            Ok(())
        })?;
        if let Some(rc) = actual_refcnt {
            if rc != expected_refs {
                target.refusals.insert(format!(
                    "data stream {stream_id} shared outside target (refcnt={rc}, inside={expected_refs})"
                ));
                continue;
            }
        }
        let mut prev_end = 0u64;
        records(disk, view, stream_id, 8, |_, (key, val)| {
            require(
                key.len() == 16 && val.len() == 24,
                "invalid file extent record",
            )?;
            let length = u64le(val, 0) & ((1 << 56) - 1);
            let logical = u64le(key, 8);
            let paddr = PAddr(u64le(val, 8));
            require(
                length > 0
                    && logical >= prev_end
                    && logical.checked_add(length).is_some()
                    && paddr.0 < blocks
                    && (paddr.0 == 0 || length.div_ceil(BLOCK) <= blocks - paddr.0),
                "invalid or overlapping file extent",
            )?;
            prev_end = logical + length;
            target.extents.push(Extent {
                logical,
                paddr,
                length,
            });
            target.deleted_keys.insert(key.to_vec());
            Ok(())
        })?;
    }

    Ok(target)
}
