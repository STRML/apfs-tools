use crate::disk::*;
use crate::tree::{by_prefix, mapping, pair, prefix, Node, Spec, Tree};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;

/// Full APFS B-tree key ordering for all subtypes mutated by the writer.
#[derive(Clone, Copy, Debug)]
pub enum KeyOrder {
    /// FS-root (subtype 14): (obj_id, kind) then kind-specific subkey.
    Fs { hashed: bool },
    /// OMAP (subtype 11) and Free Queue (subtype 10): (u64, u64) pair.
    Pair,
    /// Extentref (subtype 15): (paddr, 2) prefix.
    Extentref,
    /// Snapshot metadata (subtype 16): (id, kind) then name bytes for kind 11.
    SnapMeta,
}

impl KeyOrder {
    pub fn cmp(self, a: &[u8], b: &[u8]) -> Ordering {
        match self {
            KeyOrder::Pair => pair(a, b),
            KeyOrder::Extentref => by_prefix(a, b),
            KeyOrder::SnapMeta => by_prefix(a, b).then_with(|| {
                if prefix(a).1 == 11 {
                    a.get(10..).cmp(&b.get(10..))
                } else {
                    Ordering::Equal
                }
            }),
            KeyOrder::Fs { hashed } => by_prefix(a, b).then_with(|| match prefix(a).1 {
                4 => a.get(10..).cmp(&b.get(10..)),
                5 | 8 => a
                    .get(8..16)
                    .map(|bytes| u64le(bytes, 0))
                    .cmp(&b.get(8..16).map(|bytes| u64le(bytes, 0))),
                9 if hashed => {
                    let ha = a.get(8..12).map(|bytes| u32le(bytes, 0) >> 10);
                    let hb = b.get(8..12).map(|bytes| u32le(bytes, 0) >> 10);
                    ha.cmp(&hb).then_with(|| a.get(12..).cmp(&b.get(12..)))
                }
                9 => a.get(10..).cmp(&b.get(10..)),
                _ => Ordering::Equal,
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct FooterMeta {
    pub bt_flags: u32,
    pub bt_key_size: u32,
    pub bt_val_size: u32,
    pub bt_longest_key: u32,
    pub bt_longest_val: u32,
    pub bt_key_count: u64,
    pub bt_node_count: u64,
}

impl FooterMeta {
    pub fn from_bytes(footer: &[u8]) -> Result<Self> {
        require(footer.len() == 40, "short B-tree root footer")?;
        require(
            u32le(footer, 4) == BLOCK as u32,
            "unsupported B-tree footer node size",
        )?;
        Ok(Self {
            bt_flags: u32le(footer, 0),
            bt_key_size: u32le(footer, 8),
            bt_val_size: u32le(footer, 12),
            bt_longest_key: u32le(footer, 16),
            bt_longest_val: u32le(footer, 20),
            bt_key_count: u64le(footer, 24),
            bt_node_count: u64le(footer, 32),
        })
    }

    pub fn write_to(&self, out: &mut [u8]) {
        put_u32le(out, 0, self.bt_flags);
        put_u32le(out, 4, BLOCK as u32);
        put_u32le(out, 8, self.bt_key_size);
        put_u32le(out, 12, self.bt_val_size);
        put_u32le(out, 16, self.bt_longest_key);
        put_u32le(out, 20, self.bt_longest_val);
        put_u64le(out, 24, self.bt_key_count);
        put_u64le(out, 32, self.bt_node_count);
    }
}

#[derive(Clone, Debug)]
pub enum EntryVal {
    Leaf(Vec<u8>),
    ChildDisk(Oid),
    ChildMem(usize),
}

#[derive(Clone, Debug)]
pub struct MemEntry {
    pub key: Vec<u8>,
    pub val: EntryVal,
}

#[derive(Clone, Debug)]
pub struct MemNode {
    pub orig_oid: Option<Oid>,
    pub orig_paddr: Option<PAddr>,
    pub orig_xid: Option<Xid>,
    pub level: u16,
    pub entries: Vec<MemEntry>,
    pub dirty: bool,
}

/// Source for reading on-disk or ephemeral B-tree nodes.
pub enum NodeSource<'a> {
    Disk {
        disk: &'a mut Disk,
        omap: Option<PAddr>,
        xid: Xid,
    },
    Ephemeral {
        objects: &'a HashMap<Oid, Vec<u8>>,
    },
}

impl<'a> NodeSource<'a> {
    fn read_node(&mut self, oid: Oid, is_root: bool, spec: Spec) -> Result<Node> {
        match self {
            NodeSource::Disk { disk, omap, xid } => {
                let (address, mapped_xid) = if let Some(omap_root) = *omap {
                    let m = mapping(disk, omap_root, oid, *xid)?
                        .ok_or_else(|| format!("unmapped oid {} at xid {}", oid.0, xid.0))?;
                    (
                        m.address()?
                            .ok_or_else(|| format!("deleted oid {} at xid {}", oid.0, xid.0))?,
                        Some(m.xid),
                    )
                } else {
                    (PAddr(oid.0), None)
                };
                let node = Node::read(disk, address, is_root, spec)?;
                require(
                    node.oid == oid
                        && node.xid <= *xid
                        && mapped_xid.is_none_or(|mx| node.xid == mx),
                    &format!("B-tree node identity/xid mismatch at block {:#x}", address.0),
                )?;
                Ok(node)
            }
            NodeSource::Ephemeral { objects } => {
                let raw = objects
                    .get(&oid)
                    .ok_or_else(|| format!("missing ephemeral B-tree node oid {}", oid.0))?;
                require(raw.len() == BLOCK as usize, "ephemeral B-tree node size")?;
                check(raw, PAddr(0))?;
                let rc: Rc<[u8]> = raw.clone().into();
                let node = Node::from_bytes(rc, PAddr(0), is_root, spec)?;
                require(node.oid == oid, "ephemeral B-tree node oid mismatch")?;
                Ok(node)
            }
        }
    }
}

/// Exact Apple APFS `btn_table_space.len` rule:
/// - Fixed-KV nodes (`BTNODE_FIXED_KV_SIZE`): pre-allocated to max entries for the node size, rounded up to 64 bytes.
/// - Variable-KV nodes: `(count * 8)` rounded up to a multiple of 64 bytes (min 64).
pub fn table_space_len(count: usize, is_root: bool, is_leaf: bool, spec: Spec) -> usize {
    let end = BLOCK as usize - if is_root { 40 } else { 0 };
    if let Some((fk, fv)) = spec.fixed {
        let val_size = if is_leaf { fv } else { 8 };
        let max_entries = (end - 56) / (4 + fk + val_size);
        (max_entries * 4).next_multiple_of(64).max(64)
    } else {
        (count * 8).next_multiple_of(64).max(64)
    }
}

/// Byte size check matching APFS `btree_node_phys_t` layout.
pub fn entries_fit(entries: &[MemEntry], is_root: bool, is_leaf: bool, spec: Spec) -> bool {
    let end = BLOCK as usize - if is_root { 40 } else { 0 };
    let toc_len = table_space_len(entries.len(), is_root, is_leaf, spec);
    if spec.fixed.is_some() && entries.len() * 4 > toc_len {
        return false;
    }
    let mut keys_bytes = 0usize;
    let mut vals_bytes = 0usize;
    for e in entries {
        keys_bytes += e.key.len();
        vals_bytes += match &e.val {
            EntryVal::Leaf(v) => v.len(),
            EntryVal::ChildDisk(_) | EntryVal::ChildMem(_) => 8,
        };
    }
    56 + toc_len + keys_bytes + vals_bytes <= end
}

/// Encode a single APFS B-tree node into a 4096-byte checksummed block.
pub fn encode_node(
    oid: Oid,
    xid: Xid,
    is_root: bool,
    level: u16,
    spec: Spec,
    entries: &[(&[u8], &[u8])],
    footer: Option<&FooterMeta>,
) -> Result<Vec<u8>> {
    let is_leaf = level == 0;
    let is_fixed = spec.fixed.is_some();
    require(
        is_root == footer.is_some(),
        "B-tree root flag must match footer presence",
    )?;
    require(is_leaf || !entries.is_empty(), "empty non-leaf B-tree node")?;

    let end = BLOCK as usize - if is_root { 40 } else { 0 };
    let toc_entry_size = if is_fixed { 4 } else { 8 };
    let toc_len = table_space_len(entries.len(), is_root, is_leaf, spec);
    let keys_start = 56 + toc_len;
    require(
        keys_start <= end && entries.len() * toc_entry_size <= toc_len,
        "B-tree TOC overflows node",
    )?;

    let mut buf = vec![0u8; BLOCK as usize];
    let mut key_used = 0usize;
    let mut val_used = 0usize;

    for (i, (k, v)) in entries.iter().enumerate() {
        if let Some((fk, fv)) = spec.fixed {
            let expected_v = if is_leaf { fv } else { 8 };
            require(
                k.len() == fk && (v.len() == expected_v || (is_leaf && v.is_empty())),
                "fixed B-tree entry size mismatch",
            )?;
        } else if !is_leaf {
            require(v.len() == 8, "internal B-tree child value must be 8 bytes")?;
        }

        let k_off = key_used;
        key_used += k.len();
        require(keys_start + key_used + val_used <= end, "B-tree node overflow")?;
        buf[keys_start + k_off..keys_start + key_used].copy_from_slice(k);

        let v_off_u16: u16 = if is_leaf && is_fixed && v.is_empty() {
            0xffff // BTOFF_INVALID ghost value
        } else {
            val_used += v.len();
            require(keys_start + key_used + val_used <= end, "B-tree node overflow")?;
            let v_pos = end - val_used;
            buf[v_pos..v_pos + v.len()].copy_from_slice(v);
            val_used as u16
        };

        let toc_pos = 56 + i * toc_entry_size;
        if is_fixed {
            put_u16le(&mut buf, toc_pos, k_off as u16);
            put_u16le(&mut buf, toc_pos + 2, v_off_u16);
        } else {
            put_u16le(&mut buf, toc_pos, k_off as u16);
            put_u16le(&mut buf, toc_pos + 2, k.len() as u16);
            put_u16le(&mut buf, toc_pos + 4, v_off_u16);
            put_u16le(&mut buf, toc_pos + 6, v.len() as u16);
        }
    }

    let free_len = end - keys_start - key_used - val_used;
    let flags: u16 = u16::from(is_root) | (u16::from(is_leaf) << 1) | (u16::from(is_fixed) << 2);
    put_u16le(&mut buf, 32, flags);
    put_u16le(&mut buf, 34, level);
    put_u32le(&mut buf, 36, entries.len() as u32);
    put_u16le(&mut buf, 40, 0);
    put_u16le(&mut buf, 42, toc_len as u16);
    put_u16le(&mut buf, 44, key_used as u16);
    put_u16le(&mut buf, 46, free_len as u16);
    put_u16le(&mut buf, 48, 0xffff);
    put_u16le(&mut buf, 50, 0);
    put_u16le(&mut buf, 52, 0xffff);
    put_u16le(&mut buf, 54, 0);

    if let Some(f) = footer {
        f.write_to(&mut buf[end..end + 40]);
    }

    let o_type = spec.storage | if is_root { 2 } else { 3 };
    seal_object(&mut buf, oid.0, xid.0, o_type, spec.subtype);
    Ok(buf)
}

/// Output record for every node serialized when flushing a `CowTree`.
#[derive(Clone, Debug)]
pub struct FlushedNode {
    pub orig_oid: Option<Oid>,
    pub orig_paddr: Option<PAddr>,
    pub orig_xid: Option<Xid>,
    pub new_oid: Oid,
    pub new_paddr: PAddr,
    pub new_xid: Xid,
    pub level: u16,
    pub is_root: bool,
    pub bytes: Vec<u8>,
}

/// Path-only copy-on-write B-tree editor.
pub struct CowTree {
    pub spec: Spec,
    pub order: KeyOrder,
    pub footer: FooterMeta,
    pub nodes: Vec<MemNode>,
    pub root_idx: usize,
    pub removed_addrs: BTreeSet<PAddr>,
    pub removed_oids: Vec<(Oid, Option<PAddr>, Option<Xid>)>,
}

impl CowTree {
    pub fn open(source: &mut NodeSource<'_>, root_oid: Oid, spec: Spec, order: KeyOrder) -> Result<Self> {
        let root_node = source.read_node(root_oid, true, spec)?;
        let footer = FooterMeta::from_bytes(
            root_node
                .footer()
                .ok_or("missing footer on B-tree root node")?,
        )?;
        let mem = mem_from_node(&root_node)?;
        Ok(Self {
            spec,
            order,
            footer,
            nodes: vec![mem],
            root_idx: 0,
            removed_addrs: BTreeSet::new(),
            removed_oids: Vec::new(),
        })
    }

    pub fn is_dirty(&self) -> bool {
        self.nodes[self.root_idx].dirty
    }

    fn load_child(&mut self, source: &mut NodeSource<'_>, parent_idx: usize, slot: usize) -> Result<usize> {
        match self.nodes[parent_idx].entries[slot].val {
            EntryVal::ChildMem(idx) => Ok(idx),
            EntryVal::ChildDisk(oid) => {
                let node = source.read_node(oid, false, self.spec)?;
                let expected_level = self.nodes[parent_idx].level - 1;
                require(
                    node.level == expected_level,
                    "B-tree child level mismatch during CoW descent",
                )?;
                let mem = mem_from_node(&node)?;
                let idx = self.nodes.len();
                self.nodes.push(mem);
                self.nodes[parent_idx].entries[slot].val = EntryVal::ChildMem(idx);
                Ok(idx)
            }
            EntryVal::Leaf(_) => Err("attempted to descend into leaf entry".into()),
        }
    }

    /// Binary search: first index with `entry.key >= key` (lower bound) or `> key` (upper bound).
    fn bound(&self, node_idx: usize, key: &[u8], upper: bool) -> usize {
        let entries = &self.nodes[node_idx].entries;
        let mut lo = 0;
        let mut hi = entries.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            let ord = self.order.cmp(&entries[mid].key, key);
            if ord.is_lt() || (upper && ord.is_eq()) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }

    /// Descend from root to the leaf covering `key`, returning the path of `(node_idx, child_slot_taken)`.
    fn descend(&mut self, source: &mut NodeSource<'_>, key: &[u8]) -> Result<(Vec<(usize, usize)>, usize)> {
        let mut cur = self.root_idx;
        let mut path = Vec::new();
        while self.nodes[cur].level > 0 {
            let ub = self.bound(cur, key, true);
            let slot = ub.saturating_sub(1);
            let next = self.load_child(source, cur, slot)?;
            path.push((cur, slot));
            cur = next;
        }
        Ok((path, cur))
    }

    /// Insert or replace a leaf record `(key, val)`.
    pub fn put(&mut self, source: &mut NodeSource<'_>, key: Vec<u8>, val: Vec<u8>) -> Result<()> {
        if key.len() as u32 > self.footer.bt_longest_key {
            self.footer.bt_longest_key = key.len() as u32;
        }
        if val.len() as u32 > self.footer.bt_longest_val {
            self.footer.bt_longest_val = val.len() as u32;
        }
        let (path, leaf_idx) = self.descend(source, &key)?;
        let pos = self.bound(leaf_idx, &key, false);
        let replaced = self.nodes[leaf_idx]
            .entries
            .get(pos)
            .is_some_and(|e| self.order.cmp(&e.key, &key) == Ordering::Equal);
        if replaced {
            self.nodes[leaf_idx].entries[pos].key = key;
            self.nodes[leaf_idx].entries[pos].val = EntryVal::Leaf(val);
        } else {
            self.nodes[leaf_idx].entries.insert(
                pos,
                MemEntry {
                    key,
                    val: EntryVal::Leaf(val),
                },
            );
            self.footer.bt_key_count += 1;
        }
        self.nodes[leaf_idx].dirty = true;
        self.rebalance_up(source, path, leaf_idx)
    }

    /// Delete a leaf record by exact key. Returns `true` if the record existed and was removed.
    pub fn delete(&mut self, source: &mut NodeSource<'_>, key: &[u8]) -> Result<bool> {
        let (path, leaf_idx) = self.descend(source, key)?;
        let pos = self.bound(leaf_idx, key, false);
        let found = self.nodes[leaf_idx]
            .entries
            .get(pos)
            .is_some_and(|e| self.order.cmp(&e.key, key) == Ordering::Equal);
        if !found {
            return Ok(false);
        }
        self.nodes[leaf_idx].entries.remove(pos);
        self.footer.bt_key_count = self
            .footer
            .bt_key_count
            .checked_sub(1)
            .ok_or("bt_key_count underflow")?;
        self.nodes[leaf_idx].dirty = true;
        self.rebalance_up(source, path, leaf_idx)?;
        Ok(true)
    }

    /// Look up a leaf value by exact key without dirtying any node.
    pub fn get(&mut self, source: &mut NodeSource<'_>, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let (_, leaf_idx) = self.descend(source, key)?;
        let pos = self.bound(leaf_idx, key, false);
        if let Some(entry) = self.nodes[leaf_idx].entries.get(pos) {
            if self.order.cmp(&entry.key, key) == Ordering::Equal {
                if let EntryVal::Leaf(v) = &entry.val {
                    return Ok(Some(v.clone()));
                }
            }
        }
        Ok(None)
    }

    /// Mark the path down to an on-disk node at `target_paddr` (with known `first_key` and `target_level`)
    /// as dirty so it gets rewritten in this transaction (sharing closure).
    /// Returns `true` if the node was found and newly dirtied (or already dirty).
    pub fn touch_by_path(
        &mut self,
        source: &mut NodeSource<'_>,
        target_paddr: PAddr,
        target_level: u16,
        first_key: Option<&[u8]>,
    ) -> Result<bool> {
        if self.nodes[self.root_idx].orig_paddr == Some(target_paddr) {
            let was = self.nodes[self.root_idx].dirty;
            self.nodes[self.root_idx].dirty = true;
            return Ok(!was);
        }
        let Some(first_key) = first_key else {
            return Ok(false);
        };
        let mut cur = self.root_idx;
        let mut path = vec![cur];
        while self.nodes[cur].level > target_level {
            let ub = self.bound(cur, first_key, true);
            if ub == 0 {
                return Ok(false);
            }
            let slot = ub - 1;
            let next = self.load_child(source, cur, slot)?;
            path.push(next);
            cur = next;
        }
        if self.nodes[cur].orig_paddr != Some(target_paddr) {
            return Ok(false);
        }
        let mut any_new = false;
        for idx in path {
            if !self.nodes[idx].dirty {
                self.nodes[idx].dirty = true;
                any_new = true;
            }
        }
        Ok(any_new)
    }

    /// Collect all original on-disk block addresses that are currently dirty or removed in this tree.
    pub fn affected_orig_addrs(&self) -> BTreeSet<PAddr> {
        let mut set = self.removed_addrs.clone();
        for n in &self.nodes {
            if n.dirty {
                if let Some(a) = n.orig_paddr {
                    set.insert(a);
                }
            }
        }
        set
    }

    fn rebalance_up(
        &mut self,
        source: &mut NodeSource<'_>,
        mut path: Vec<(usize, usize)>,
        mut child_idx: usize,
    ) -> Result<()> {
        while let Some((parent_idx, slot)) = path.pop() {
            self.nodes[parent_idx].dirty = true;
            let is_leaf = self.nodes[child_idx].level == 0;

            if self.nodes[child_idx].entries.is_empty() {
                // Remove empty non-root node completely.
                if let Some(addr) = self.nodes[child_idx].orig_paddr {
                    self.removed_addrs.insert(addr);
                }
                if let Some(oid) = self.nodes[child_idx].orig_oid {
                    self.removed_oids.push((
                        oid,
                        self.nodes[child_idx].orig_paddr,
                        self.nodes[child_idx].orig_xid,
                    ));
                }
                self.nodes[child_idx].dirty = false;
                self.footer.bt_node_count = self
                    .footer
                    .bt_node_count
                    .checked_sub(1)
                    .ok_or("bt_node_count underflow")?;
                self.nodes[parent_idx].entries.remove(slot);
                child_idx = parent_idx;
                continue;
            }

            // Keep parent separator key synchronized with child's first key.
            let first_key = self.nodes[child_idx].entries[0].key.clone();
            self.nodes[parent_idx].entries[slot].key = first_key;

            // Split if child overflows a 4096-byte non-root node.
            if !entries_fit(&self.nodes[child_idx].entries, false, is_leaf, self.spec) {
                let right_entries = split_entries(&mut self.nodes[child_idx].entries, false, is_leaf, self.spec)?;
                let right_sep = right_entries[0].key.clone();
                let right_level = self.nodes[child_idx].level;
                let right_idx = self.nodes.len();
                self.nodes.push(MemNode {
                    orig_oid: None,
                    orig_paddr: None,
                    orig_xid: None,
                    level: right_level,
                    entries: right_entries,
                    dirty: true,
                });
                self.footer.bt_node_count += 1;
                self.nodes[parent_idx].entries.insert(
                    slot + 1,
                    MemEntry {
                        key: right_sep,
                        val: EntryVal::ChildMem(right_idx),
                    },
                );
            }

            child_idx = parent_idx;
        }

        // If all children were removed from an internal root, demote it to an empty leaf root.
        if self.nodes[self.root_idx].level > 0 && self.nodes[self.root_idx].entries.is_empty() {
            self.nodes[self.root_idx].level = 0;
            self.nodes[self.root_idx].dirty = true;
        }

        // Now handle root: collapse if single-child internal root fits, or split if root overflows.
        loop {
            let root = self.root_idx;
            if self.nodes[root].level == 0 || self.nodes[root].entries.len() != 1 {
                break;
            }
            let only_idx = self.load_child(source, root, 0)?;
            let child_is_leaf = self.nodes[only_idx].level == 0;
            if !entries_fit(&self.nodes[only_idx].entries, true, child_is_leaf, self.spec) {
                break;
            }
            // Collapse: adopt child's entries and level into root, retire child node.
            if let Some(addr) = self.nodes[only_idx].orig_paddr {
                self.removed_addrs.insert(addr);
            }
            if let Some(oid) = self.nodes[only_idx].orig_oid {
                self.removed_oids.push((
                    oid,
                    self.nodes[only_idx].orig_paddr,
                    self.nodes[only_idx].orig_xid,
                ));
            }
            let child_level = self.nodes[only_idx].level;
            let child_entries = std::mem::take(&mut self.nodes[only_idx].entries);
            self.nodes[only_idx].dirty = false;
            self.nodes[root].level = child_level;
            self.nodes[root].entries = child_entries;
            self.nodes[root].dirty = true;
            self.footer.bt_node_count = self
                .footer
                .bt_node_count
                .checked_sub(1)
                .ok_or("bt_node_count underflow on collapse")?;
        }

        while !entries_fit(
            &self.nodes[self.root_idx].entries,
            true,
            self.nodes[self.root_idx].level == 0,
            self.spec,
        ) {
            let old_root = self.root_idx;
            let old_level = self.nodes[old_root].level;
            let is_leaf = old_level == 0;
            let right_entries =
                split_entries(&mut self.nodes[old_root].entries, false, is_leaf, self.spec)?;
            let left_sep = self.nodes[old_root].entries[0].key.clone();
            let right_sep = right_entries[0].key.clone();
            let old_root_orig_oid = self.nodes[old_root].orig_oid.take();
            let old_root_orig_paddr = self.nodes[old_root].orig_paddr.take();
            let old_root_orig_xid = self.nodes[old_root].orig_xid.take();

            let right_idx = self.nodes.len();
            self.nodes.push(MemNode {
                orig_oid: None,
                orig_paddr: None,
                orig_xid: None,
                level: old_level,
                entries: right_entries,
                dirty: true,
            });
            let new_root_idx = self.nodes.len();
            self.nodes.push(MemNode {
                orig_oid: old_root_orig_oid,
                orig_paddr: old_root_orig_paddr,
                orig_xid: old_root_orig_xid,
                level: old_level + 1,
                entries: vec![
                    MemEntry {
                        key: left_sep,
                        val: EntryVal::ChildMem(old_root),
                    },
                    MemEntry {
                        key: right_sep,
                        val: EntryVal::ChildMem(right_idx),
                    },
                ],
                dirty: true,
            });
            self.root_idx = new_root_idx;
            self.footer.bt_node_count += 2;
        }
        Ok(())
    }

    /// Serialize all dirty nodes bottom-up.
    /// `alloc_node(orig_oid, orig_paddr, is_root)` returns `(new_oid, new_paddr, new_xid)`.
    pub fn flush(
        &mut self,
        mut alloc_node: impl FnMut(Option<Oid>, Option<PAddr>, bool) -> Result<(Oid, PAddr, Xid)>,
    ) -> Result<(Oid, PAddr, Vec<FlushedNode>)> {
        let mut flushed = Vec::new();
        let (root_oid, root_paddr) =
            self.flush_rec(self.root_idx, true, &mut alloc_node, &mut flushed)?;
        Ok((root_oid, root_paddr, flushed))
    }

    fn flush_rec(
        &mut self,
        idx: usize,
        is_root: bool,
        alloc_node: &mut impl FnMut(Option<Oid>, Option<PAddr>, bool) -> Result<(Oid, PAddr, Xid)>,
        flushed: &mut Vec<FlushedNode>,
    ) -> Result<(Oid, PAddr)> {
        if !self.nodes[idx].dirty {
            let oid = self.nodes[idx]
                .orig_oid
                .ok_or("clean node missing orig_oid")?;
            let paddr = self.nodes[idx].orig_paddr.unwrap_or(PAddr(0));
            return Ok((oid, paddr));
        }

        let level = self.nodes[idx].level;
        let count = self.nodes[idx].entries.len();

        // First flush dirty children so we know their new OIDs/PAddrs.
        let mut child_oids: Vec<Option<Oid>> = vec![None; count];
        if level > 0 {
            for slot in 0..count {
                match self.nodes[idx].entries[slot].val {
                    EntryVal::ChildDisk(oid) => child_oids[slot] = Some(oid),
                    EntryVal::ChildMem(cidx) => {
                        let (c_oid, _) = self.flush_rec(cidx, false, alloc_node, flushed)?;
                        child_oids[slot] = Some(c_oid);
                    }
                    EntryVal::Leaf(_) => return Err("leaf entry inside internal node".into()),
                }
            }
        }

        let orig_oid = self.nodes[idx].orig_oid;
        let orig_paddr = self.nodes[idx].orig_paddr;
        let orig_xid = self.nodes[idx].orig_xid;
        let (new_oid, new_paddr, new_xid) = alloc_node(orig_oid, orig_paddr, is_root)?;

        // Build borrowed slice pairs for encode_node.
        let mut encoded_vals: Vec<[u8; 8]> = Vec::new();
        if level > 0 {
            encoded_vals.reserve(count);
            for slot in 0..count {
                encoded_vals.push(child_oids[slot].unwrap().0.to_le_bytes());
            }
        }

        let mut pairs: Vec<(&[u8], &[u8])> = Vec::with_capacity(count);
        for slot in 0..count {
            let k = self.nodes[idx].entries[slot].key.as_slice();
            let v = if level == 0 {
                match &self.nodes[idx].entries[slot].val {
                    EntryVal::Leaf(bytes) => bytes.as_slice(),
                    _ => return Err("child entry inside leaf node".into()),
                }
            } else {
                encoded_vals[slot].as_slice()
            };
            pairs.push((k, v));
        }

        let footer = is_root.then_some(&self.footer);
        let bytes = encode_node(new_oid, new_xid, is_root, level, self.spec, &pairs, footer)?;
        flushed.push(FlushedNode {
            orig_oid,
            orig_paddr,
            orig_xid,
            new_oid,
            new_paddr,
            new_xid,
            level,
            is_root,
            bytes,
        });
        Ok((new_oid, new_paddr))
    }
}

fn mem_from_node(node: &Node) -> Result<MemNode> {
    let mut entries = Vec::with_capacity(node.count);
    for i in 0..node.count {
        let (k, v) = node.entry(i)?;
        let val = if node.level == 0 {
            EntryVal::Leaf(v.to_vec())
        } else {
            EntryVal::ChildDisk(Oid(u64le(v, 0)))
        };
        entries.push(MemEntry {
            key: k.to_vec(),
            val,
        });
    }
    Ok(MemNode {
        orig_oid: Some(node.oid),
        orig_paddr: Some(node.address),
        orig_xid: Some(node.xid),
        level: node.level,
        entries,
        dirty: false,
    })
}

/// Split `entries` into two non-empty halves that both fit in a 4096-byte node.
fn split_entries(
    entries: &mut Vec<MemEntry>,
    is_root: bool,
    is_leaf: bool,
    spec: Spec,
) -> Result<Vec<MemEntry>> {
    require(entries.len() >= 2, "cannot split B-tree node with < 2 entries")?;
    let entry_cost = |e: &MemEntry| -> usize {
        let toc = if spec.fixed.is_some() { 4 } else { 8 };
        let vlen = match &e.val {
            EntryVal::Leaf(v) => v.len(),
            _ => 8,
        };
        toc + e.key.len() + vlen
    };
    let total: usize = entries.iter().map(entry_cost).sum();
    let mut acc = 0usize;
    let mut split_at = 1usize;
    for (i, e) in entries.iter().enumerate() {
        acc += entry_cost(e);
        if i + 1 < entries.len() && acc * 2 >= total {
            split_at = i + 1;
            break;
        }
    }
    // Fine-tune split_at if one side overflows.
    for delta in [0isize, -1, 1, -2, 2] {
        let cand = (split_at as isize + delta).clamp(1, (entries.len() - 1) as isize) as usize;
        if entries_fit(&entries[..cand], is_root, is_leaf, spec)
            && entries_fit(&entries[cand..], is_root, is_leaf, spec)
        {
            return Ok(entries.split_off(cand));
        }
    }
    Err("B-tree split cannot fit both halves into 4096-byte nodes".into())
}

/// Helper to read all leaf records from a small physical/ephemeral tree (used in tests/verification).
pub fn collect_all_records(tree: Tree, disk: &mut Disk) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::new();
    tree.walk(disk, None, |_, (k, v)| {
        out.push((k.to_vec(), v.to_vec()));
        Ok(())
    })?;
    Ok(out)
}
