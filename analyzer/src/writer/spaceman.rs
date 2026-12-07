use crate::disk::*;
use crate::extentref::Blocks;
use crate::tree::Spec;
use crate::writer::btree::{CowTree, KeyOrder, NodeSource};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const SM_IP_BM_INVALID: u16 = 0xffff;

/// Copy-on-write mutator for the APFS 16 TB CAB/CIB Space Manager, internal pool bitmap ring,
/// and main/IP free queues.
pub struct SpaceMutator {
    pub raw: Vec<u8>,
    pub new_xid: Xid,
    pub prev_xid: Xid,
    pub total_blocks: u64,

    // Main device geometry
    pub per_chunk: u64,
    pub per_cib: u64,
    pub per_cab: u64,
    pub chunks: u64,
    pub cibs: u64,
    pub cabs: u64,
    pub main_free_count: u64,
    pub addr_offset: usize,

    // Internal pool geometry & bitmap ring
    pub ip_base: u64,
    pub ip_block_count: u64,
    pub ip_bm_size_in_blocks: usize,
    pub ip_bm_ring_len: usize,
    pub ip_bm_base: u64,
    pub ip_bm_free_head: u16,
    pub ip_bm_free_tail: u16,
    pub ip_bm_xid_offset: usize,
    pub ip_bitmap_offset: usize,
    pub ip_bm_free_next_offset: usize,

    // Protected ranges that must never be allocated from SD_MAIN
    protected: Vec<Blocks>,

    // Cached/dirty internal pool bitmap blocks: ip_bm_chunk_idx -> (bytes, dirty)
    ip_bm_blocks: BTreeMap<usize, (Vec<u8>, bool)>,
    // Cached/dirty main-pool CABs: cab_idx -> (orig_paddr, bytes, dirty)
    cab_cache: BTreeMap<u64, (PAddr, Vec<u8>, bool)>,
    // Cached/dirty main-pool CIBs: cib_idx -> (orig_paddr, bytes, dirty)
    cib_cache: BTreeMap<u64, (PAddr, Vec<u8>, bool)>,
    // Cached/dirty chunk bitmaps: chunk_idx -> (orig_bm_paddr, bytes, dirty)
    chunk_bm_cache: BTreeMap<u64, (PAddr, Vec<u8>, bool)>,

    // Allocation cursor to keep scans fast
    next_chunk_hint: u64,
    next_ip_hint: u64,

    // Queued frees for this transaction
    pub freed_main: Vec<Blocks>,
    pub freed_ip: Vec<Blocks>,
    pub allocated_main: u64,
    pub allocated_ip: u64,
}

impl SpaceMutator {
    pub fn open(
        disk: &mut Disk,
        sm_bytes: Vec<u8>,
        nx: &[u8],
        new_xid: Xid,
    ) -> Result<Self> {
        let total_blocks = disk.blocks;
        let prev_xid = Xid(u64le(&sm_bytes, 16));
        let per_chunk = u64::from(u32le(&sm_bytes, 36));
        let per_cib = u64::from(u32le(&sm_bytes, 40));
        let per_cab = u64::from(u32le(&sm_bytes, 44));
        let chunks = u64le(&sm_bytes, 56);
        let cibs = u64::from(u32le(&sm_bytes, 64));
        let cabs = u64::from(u32le(&sm_bytes, 68));
        let main_free_count = u64le(&sm_bytes, 72);
        let addr_offset = u32le(&sm_bytes, 80) as usize;

        let ip_block_count = u64le(&sm_bytes, 152);
        let ip_bm_size_in_blocks = u32le(&sm_bytes, 160) as usize;
        let ip_bm_ring_len = u32le(&sm_bytes, 164) as usize;
        let ip_bm_base = u64le(&sm_bytes, 168);
        let ip_base = u64le(&sm_bytes, 176);

        let ip_bm_free_head = u16le(&sm_bytes, 320);
        let ip_bm_free_tail = u16le(&sm_bytes, 322);
        let ip_bm_xid_offset = u32le(&sm_bytes, 324) as usize;
        let ip_bitmap_offset = u32le(&sm_bytes, 328) as usize;
        let ip_bm_free_next_offset = u32le(&sm_bytes, 332) as usize;

        require(
            u32le(&sm_bytes, 32) == BLOCK as u32
                && u64le(&sm_bytes, 48) == total_blocks
                && u64le(&sm_bytes, 88) == 0
                && (1..=BLOCK * 8).contains(&per_chunk)
                && (1..=(BLOCK - 40) / 32).contains(&per_cib)
                && (1..=(BLOCK - 40) / 8).contains(&per_cab)
                && chunks == total_blocks.div_ceil(per_chunk)
                && cibs == chunks.div_ceil(per_cib)
                && (cabs == 0 || cabs == cibs.div_ceil(per_cab)),
            "unsupported or invalid space manager geometry",
        )?;
        require(
            ip_base <= total_blocks
                && ip_block_count <= total_blocks - ip_base
                && ip_bm_size_in_blocks > 0
                && ip_bm_ring_len >= ip_bm_size_in_blocks
                && ip_bm_base <= total_blocks
                && (ip_bm_ring_len as u64) <= total_blocks - ip_bm_base,
            "invalid space manager internal pool geometry",
        )?;
        require(
            ip_bm_xid_offset + ip_bm_size_in_blocks * 8 <= sm_bytes.len()
                && ip_bitmap_offset + ip_bm_size_in_blocks * 2 <= sm_bytes.len()
                && ip_bm_free_next_offset + ip_bm_ring_len * 2 <= sm_bytes.len(),
            "space manager IP bitmap tables out of bounds",
        )?;

        // Protect block 0, descriptor ring, data ring, IP bitmap ring, and IP pool from SD_MAIN allocation.
        let desc_base = u64le(nx, 112);
        let desc_count = u64::from(u32le(nx, 104) & 0x7fffffff);
        let data_base = u64le(nx, 120);
        let data_count = u64::from(u32le(nx, 108));
        let protected = vec![
            0..1,
            desc_base..desc_base + desc_count,
            data_base..data_base + data_count,
            ip_bm_base..ip_bm_base + ip_bm_ring_len as u64,
            ip_base..ip_base + ip_block_count,
        ];

        Ok(Self {
            raw: sm_bytes,
            new_xid,
            prev_xid,
            total_blocks,
            per_chunk,
            per_cib,
            per_cab,
            chunks,
            cibs,
            cabs,
            main_free_count,
            addr_offset,
            ip_base,
            ip_block_count,
            ip_bm_size_in_blocks,
            ip_bm_ring_len,
            ip_bm_base,
            ip_bm_free_head,
            ip_bm_free_tail,
            ip_bm_xid_offset,
            ip_bitmap_offset,
            ip_bm_free_next_offset,
            protected,
            ip_bm_blocks: BTreeMap::new(),
            cab_cache: BTreeMap::new(),
            cib_cache: BTreeMap::new(),
            chunk_bm_cache: BTreeMap::new(),
            next_chunk_hint: 0,
            next_ip_hint: 0,
            freed_main: Vec::new(),
            freed_ip: Vec::new(),
            allocated_main: 0,
            allocated_ip: 0,
        })
    }

    fn is_protected_main(&self, block: u64) -> bool {
        self.protected.iter().any(|r| r.contains(&block))
    }

    fn load_cab(&mut self, disk: &mut Disk, cab_idx: u64) -> Result<&mut (PAddr, Vec<u8>, bool)> {
        if !self.cab_cache.contains_key(&cab_idx) {
            let paddr = PAddr(u64le(&self.raw, self.addr_offset + cab_idx as usize * 8));
            let raw = disk.object(paddr, 6)?;
            let expected = self.per_cab.min(self.cibs - cab_idx * self.per_cab);
            require(
                u32le(&raw, 24) == 0x40000006
                    && u64le(&raw, 8) == paddr.0
                    && u64::from(u32le(&raw, 32)) == cab_idx
                    && u64::from(u32le(&raw, 36)) == expected,
                "invalid CAB header",
            )?;
            self.cab_cache.insert(cab_idx, (paddr, raw.to_vec(), false));
        }
        Ok(self.cab_cache.get_mut(&cab_idx).unwrap())
    }

    fn cib_paddr(&mut self, disk: &mut Disk, cib_idx: u64) -> Result<PAddr> {
        if self.cabs == 0 {
            Ok(PAddr(u64le(&self.raw, self.addr_offset + cib_idx as usize * 8)))
        } else {
            let cab_idx = cib_idx / self.per_cab;
            let slot = (cib_idx % self.per_cab) as usize;
            let (_, cab, _) = self.load_cab(disk, cab_idx)?;
            Ok(PAddr(u64le(cab, 40 + slot * 8)))
        }
    }

    fn load_cib(&mut self, disk: &mut Disk, cib_idx: u64) -> Result<()> {
        if self.cib_cache.contains_key(&cib_idx) {
            return Ok(());
        }
        let paddr = self.cib_paddr(disk, cib_idx)?;
        let raw = disk.object(paddr, 7)?;
        let expected = self.per_cib.min(self.chunks - cib_idx * self.per_cib);
        require(
            u32le(&raw, 24) == 0x40000007
                && u64le(&raw, 8) == paddr.0
                && u64::from(u32le(&raw, 32)) == cib_idx
                && u64::from(u32le(&raw, 36)) == expected,
            "invalid CIB header",
        )?;
        self.cib_cache.insert(cib_idx, (paddr, raw.to_vec(), false));
        Ok(())
    }

    /// Allocate one 4 KiB block from `SD_MAIN` (guaranteed clear in current bitmap and not protected).
    pub fn alloc_main(&mut self, disk: &mut Disk) -> Result<PAddr> {
        require(self.main_free_count > 0, "container SD_MAIN free space exhausted")?;
        for step in 0..self.chunks {
            let chunk_idx = (self.next_chunk_hint + step) % self.chunks;
            let cib_idx = chunk_idx / self.per_cib;
            self.load_cib(disk, cib_idx)?;
            let at = 40 + (chunk_idx % self.per_cib) as usize * 32;
            let (chunk_start, chunk_count, chunk_free, bm_paddr) = {
                let (_, cib, _) = self.cib_cache.get(&cib_idx).unwrap();
                (
                    u64le(cib, at + 8),
                    u64::from(u32le(cib, at + 16)),
                    u64::from(u32le(cib, at + 20)),
                    PAddr(u64le(cib, at + 24)),
                )
            };
            if chunk_free == 0 {
                continue;
            }
            if !self.chunk_bm_cache.contains_key(&chunk_idx) {
                let bm_bytes = if bm_paddr.0 != 0 {
                    disk.raw(bm_paddr)?.to_vec()
                } else {
                    vec![0u8; BLOCK as usize]
                };
                self.chunk_bm_cache
                    .insert(chunk_idx, (bm_paddr, bm_bytes, false));
            }
            // Find a clear bit in this chunk that is not in any protected region.
            let found_bit = {
                let (_, bm, _) = self.chunk_bm_cache.get(&chunk_idx).unwrap();
                let mut hit = None;
                let full_words = (chunk_count / 64) as usize;
                for w in 0..full_words {
                    let word = u64le(bm, w * 8);
                    if word == u64::MAX {
                        continue;
                    }
                    let mut inv = !word;
                    while inv != 0 {
                        let b = inv.trailing_zeros() as u64;
                        let bit_idx = w as u64 * 64 + b;
                        let cand = chunk_start + bit_idx;
                        if !self.is_protected_main(cand) {
                            hit = Some(bit_idx);
                            break;
                        }
                        inv &= inv - 1;
                    }
                    if hit.is_some() {
                        break;
                    }
                }
                if hit.is_none() {
                    for bit_idx in (full_words as u64 * 64)..chunk_count {
                        let byte = bm[(bit_idx / 8) as usize];
                        if byte & (1u8 << (bit_idx % 8)) == 0 {
                            let cand = chunk_start + bit_idx;
                            if !self.is_protected_main(cand) {
                                hit = Some(bit_idx);
                                break;
                            }
                        }
                    }
                }
                hit
            };
            if let Some(bit_idx) = found_bit {
                let (_, bm, bm_dirty) = self.chunk_bm_cache.get_mut(&chunk_idx).unwrap();
                bm[(bit_idx / 8) as usize] |= 1u8 << (bit_idx % 8);
                *bm_dirty = true;
                let (_, cib, cib_dirty) = self.cib_cache.get_mut(&cib_idx).unwrap();
                put_u64le(cib, at, self.new_xid.0);
                put_u32le(cib, at + 20, (chunk_free - 1) as u32);
                *cib_dirty = true;
                self.main_free_count -= 1;
                self.allocated_main += 1;
                self.next_chunk_hint = chunk_idx;
                return Ok(PAddr(chunk_start + bit_idx));
            }
        }
        Err("no free unreserved block found in SD_MAIN bitmaps".into())
    }

    /// Queue a physical block or range in `SD_MAIN` for deferred free in `SFQ_MAIN` at `new_xid`.
    /// Bitmap bits stay set so the previous checkpoint remains completely intact.
    pub fn queue_free_main(&mut self, range: Blocks) {
        if range.start < range.end {
            self.freed_main.push(range);
        }
    }

    fn load_ip_bm_block(&mut self, disk: &mut Disk, bm_idx: usize) -> Result<()> {
        if self.ip_bm_blocks.contains_key(&bm_idx) {
            return Ok(());
        }
        let ring_slot = u16le(&self.raw, self.ip_bitmap_offset + bm_idx * 2) as u64;
        require(
            ring_slot < self.ip_bm_ring_len as u64,
            "invalid IP bitmap ring slot",
        )?;
        let raw = disk.raw(PAddr(self.ip_bm_base + ring_slot))?.to_vec();
        self.ip_bm_blocks.insert(bm_idx, (raw, false));
        Ok(())
    }

    /// Allocate one 4 KiB block from the Internal Pool (`IP`), setting its bit in the IP bitmap.
    pub fn alloc_ip(&mut self, disk: &mut Disk) -> Result<PAddr> {
        let bits_per_block = BLOCK * 8;
        for step in 0..self.ip_block_count {
            let idx = (self.next_ip_hint + step) % self.ip_block_count;
            let bm_idx = (idx / bits_per_block) as usize;
            let bit_in_blk = (idx % bits_per_block) as usize;
            self.load_ip_bm_block(disk, bm_idx)?;
            let (bm, dirty) = self.ip_bm_blocks.get_mut(&bm_idx).unwrap();
            let mask = 1u8 << (bit_in_blk % 8);
            if bm[bit_in_blk / 8] & mask == 0 {
                bm[bit_in_blk / 8] |= mask;
                *dirty = true;
                self.allocated_ip += 1;
                self.next_ip_hint = (idx + 1) % self.ip_block_count;
                return Ok(PAddr(self.ip_base + idx));
            }
        }
        Err("space manager internal pool (IP) exhausted".into())
    }

    /// Finalize all CoW metadata blocks (chunk bitmaps, CIBs, CABs, IP bitmap ring blocks),
    /// update `SFQ_IP` and `SFQ_MAIN` ephemeral B-trees, and return:
    /// - `stage1_blocks`: physical `(PAddr, 4096-byte block)` writes for Stage 1
    /// - `updated_sm`: finalized (not yet sealed) `spaceman_phys_t` bytes
    /// - `updated_ephemeral`: updated ephemeral free-queue B-tree nodes (`Oid -> bytes`)
    /// - `removed_ephemeral`: ephemeral OIDs removed if a free-queue tree shrunk
    pub fn finalize(
        mut self,
        disk: &mut Disk,
        checkpoint_objects: &HashMap<Oid, Vec<u8>>,
        next_oid: &mut u64,
    ) -> Result<FinalizedSpace> {
        let mut stage1_blocks: Vec<(PAddr, Vec<u8>)> = Vec::new();

        // 1. Write all dirty chunk bitmaps to newly allocated IP blocks; update their CIBs.
        let dirty_chunks: Vec<u64> = self
            .chunk_bm_cache
            .iter()
            .filter_map(|(&idx, (_, _, d))| d.then_some(idx))
            .collect();
        for chunk_idx in dirty_chunks {
            let new_bm_paddr = self.alloc_ip(disk)?;
            let (orig_bm_paddr, bm_bytes, _) = self.chunk_bm_cache.remove(&chunk_idx).unwrap();
            if orig_bm_paddr.0 != 0 {
                self.freed_ip.push(orig_bm_paddr.0..orig_bm_paddr.0 + 1);
            }
            stage1_blocks.push((new_bm_paddr, bm_bytes));

            let cib_idx = chunk_idx / self.per_cib;
            self.load_cib(disk, cib_idx)?;
            let at = 40 + (chunk_idx % self.per_cib) as usize * 32;
            let (_, cib, cib_dirty) = self.cib_cache.get_mut(&cib_idx).unwrap();
            put_u64le(cib, at, self.new_xid.0);
            put_u64le(cib, at + 24, new_bm_paddr.0);
            *cib_dirty = true;
        }

        // 2. Write all dirty CIBs to newly allocated IP blocks; update CABs (or spaceman table).
        let dirty_cibs: Vec<u64> = self
            .cib_cache
            .iter()
            .filter_map(|(&idx, (_, _, d))| d.then_some(idx))
            .collect();
        for cib_idx in dirty_cibs {
            let new_cib_paddr = self.alloc_ip(disk)?;
            let (orig_cib_paddr, mut cib_bytes, _) = self.cib_cache.remove(&cib_idx).unwrap();
            self.freed_ip.push(orig_cib_paddr.0..orig_cib_paddr.0 + 1);
            seal_object(&mut cib_bytes, new_cib_paddr.0, self.new_xid.0, 0x40000007, 0);
            stage1_blocks.push((new_cib_paddr, cib_bytes));

            if self.cabs == 0 {
                put_u64le(
                    &mut self.raw,
                    self.addr_offset + cib_idx as usize * 8,
                    new_cib_paddr.0,
                );
            } else {
                let cab_idx = cib_idx / self.per_cab;
                let slot = (cib_idx % self.per_cab) as usize;
                let (_, cab, cab_dirty) = self.load_cab(disk, cab_idx)?;
                put_u64le(cab, 40 + slot * 8, new_cib_paddr.0);
                *cab_dirty = true;
            }
        }

        // 3. Write all dirty CABs to newly allocated IP blocks; update spaceman table.
        let dirty_cabs: Vec<u64> = self
            .cab_cache
            .iter()
            .filter_map(|(&idx, (_, _, d))| d.then_some(idx))
            .collect();
        for cab_idx in dirty_cabs {
            let new_cab_paddr = self.alloc_ip(disk)?;
            let (orig_cab_paddr, mut cab_bytes, _) = self.cab_cache.remove(&cab_idx).unwrap();
            self.freed_ip.push(orig_cab_paddr.0..orig_cab_paddr.0 + 1);
            seal_object(&mut cab_bytes, new_cab_paddr.0, self.new_xid.0, 0x40000006, 0);
            stage1_blocks.push((new_cab_paddr, cab_bytes));
            put_u64le(
                &mut self.raw,
                self.addr_offset + cab_idx as usize * 8,
                new_cab_paddr.0,
            );
        }

        // 4. Advance IP bitmap ring for every dirty IP bitmap block.
        let dirty_ip_bms: Vec<usize> = self
            .ip_bm_blocks
            .iter()
            .filter_map(|(&idx, (_, d))| d.then_some(idx))
            .collect();
        for bm_idx in dirty_ip_bms {
            let (bm_bytes, _) = self.ip_bm_blocks.remove(&bm_idx).unwrap();
            let old_slot = u16le(&self.raw, self.ip_bitmap_offset + bm_idx * 2);
            let new_slot = self.ip_bm_free_head;
            require(
                new_slot != SM_IP_BM_INVALID
                    && (new_slot as usize) < self.ip_bm_ring_len
                    && new_slot != old_slot,
                "space manager IP bitmap ring exhausted",
            )?;

            // Pop new_slot from the head of the FIFO free list (oldest retired ring slot).
            let next_free = u16le(&self.raw, self.ip_bm_free_next_offset + new_slot as usize * 2);
            self.ip_bm_free_head = next_free;
            if self.ip_bm_free_head == SM_IP_BM_INVALID {
                self.ip_bm_free_tail = SM_IP_BM_INVALID;
            }
            put_u16le(
                &mut self.raw,
                self.ip_bm_free_next_offset + new_slot as usize * 2,
                SM_IP_BM_INVALID,
            );

            // Push old_slot onto the tail of the FIFO free list so the previous checkpoint stays intact.
            if self.ip_bm_free_tail == SM_IP_BM_INVALID {
                self.ip_bm_free_head = old_slot;
                self.ip_bm_free_tail = old_slot;
            } else {
                put_u16le(
                    &mut self.raw,
                    self.ip_bm_free_next_offset + self.ip_bm_free_tail as usize * 2,
                    old_slot,
                );
                self.ip_bm_free_tail = old_slot;
            }
            put_u16le(
                &mut self.raw,
                self.ip_bm_free_next_offset + old_slot as usize * 2,
                SM_IP_BM_INVALID,
            );

            // Install new_slot in ip_bitmap[bm_idx] and stamp ip_bm_xid[bm_idx] = new_xid.
            put_u16le(&mut self.raw, self.ip_bitmap_offset + bm_idx * 2, new_slot);
            put_u64le(
                &mut self.raw,
                self.ip_bm_xid_offset + bm_idx * 8,
                self.new_xid.0,
            );
            stage1_blocks.push((PAddr(self.ip_bm_base + new_slot as u64), bm_bytes));
        }

        // Write updated main_free_count and IP ring head/tail into spaceman_phys_t.
        put_u64le(&mut self.raw, 72, self.main_free_count);
        put_u16le(&mut self.raw, 320, self.ip_bm_free_head);
        put_u16le(&mut self.raw, 322, self.ip_bm_free_tail);

        // 5. Insert queued frees into SFQ_IP (index 0, offset 200) and SFQ_MAIN (index 1, offset 240).
        let mut updated_ephemeral: HashMap<Oid, Vec<u8>> = HashMap::new();
        let mut removed_ephemeral: BTreeSet<Oid> = BTreeSet::new();

        for (fq_idx, raw_frees) in [(0usize, self.freed_ip), (1usize, self.freed_main)] {
            let coalesced = crate::extentref::union(raw_frees);
            if coalesced.is_empty() {
                continue;
            }
            let fq_off = 200 + fq_idx * 40;
            let old_count = u64le(&self.raw, fq_off);
            let tree_oid = Oid(u64le(&self.raw, fq_off + 8));
            let oldest_xid = u64le(&self.raw, fq_off + 16);
            let node_limit = u64::from(u16le(&self.raw, fq_off + 24));
            require(tree_oid.0 != 0, "missing free queue tree OID")?;

            let spec = Spec {
                subtype: 9,
                storage: 0x80000000,
                fixed: Some((16, 8)),
            };
            let mut src = NodeSource::Ephemeral {
                objects: checkpoint_objects,
            };
            let mut tree = CowTree::open(&mut src, tree_oid, spec, KeyOrder::Pair)?;

            let mut added_blocks = 0u64;
            for r in &coalesced {
                let len = r.end - r.start;
                added_blocks += len;
                let mut key = [0u8; 16];
                put_u64le(&mut key, 0, self.new_xid.0);
                put_u64le(&mut key, 8, r.start);
                // APFS convention: ghost value (empty slice -> BTOFF_INVALID) for 1-block free,
                // explicit u64 count for multi-block free.
                let val = if len == 1 {
                    Vec::new()
                } else {
                    len.to_le_bytes().to_vec()
                };
                tree.put(&mut src, key.to_vec(), val)?;
            }

            if node_limit > 0 && tree.footer.bt_node_count > node_limit {
                return Err(format!(
                    "free queue {} exceeded node limit ({} > {})",
                    fq_idx, tree.footer.bt_node_count, node_limit
                ));
            }

            let new_xid = self.new_xid;
            let (new_root_oid, _, flushed) = tree.flush(|orig_oid, _, _| {
                let oid = match orig_oid {
                    Some(o) => o,
                    None => {
                        let o = Oid(*next_oid);
                        *next_oid += 1;
                        o
                    }
                };
                Ok((oid, PAddr(0), new_xid))
            })?;
            for (rem_oid, _, _) in &tree.removed_oids {
                removed_ephemeral.insert(*rem_oid);
            }
            for f in flushed {
                removed_ephemeral.remove(&f.new_oid);
                updated_ephemeral.insert(f.new_oid, f.bytes);
            }

            put_u64le(&mut self.raw, fq_off, old_count + added_blocks);
            put_u64le(&mut self.raw, fq_off + 8, new_root_oid.0);
            if oldest_xid == 0 {
                put_u64le(&mut self.raw, fq_off + 16, self.new_xid.0);
            }
        }

        Ok(FinalizedSpace {
            stage1_blocks,
            spaceman_bytes: self.raw,
            updated_ephemeral,
            removed_ephemeral,
            allocated_main: self.allocated_main,
            allocated_ip: self.allocated_ip,
        })
    }
}

pub struct FinalizedSpace {
    pub stage1_blocks: Vec<(PAddr, Vec<u8>)>,
    pub spaceman_bytes: Vec<u8>,
    pub updated_ephemeral: HashMap<Oid, Vec<u8>>,
    pub removed_ephemeral: BTreeSet<Oid>,
    pub allocated_main: u64,
    pub allocated_ip: u64,
}
