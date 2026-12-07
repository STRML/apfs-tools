use crate::disk::*;
use std::cmp::Ordering;
use std::rc::Rc;

pub type Compare = fn(&[u8], &[u8]) -> Ordering;
pub type Record<'a> = (&'a [u8], &'a [u8]);

pub fn pair(a: &[u8], b: &[u8]) -> Ordering {
    (u64le(a, 0), u64le(a, 8)).cmp(&(u64le(b, 0), u64le(b, 8)))
}

pub struct Node {
    data: Rc<[u8]>,
    pub address: PAddr,
    pub oid: Oid,
    pub xid: Xid,
    pub level: u16,
    pub total: Option<u64>,
    toc: usize,
    keys: usize,
    end: usize,
    pub count: usize,
    layout: Option<(usize, usize)>,
}

impl Node {
    pub fn raw_data(&self) -> &[u8] {
        &self.data
    }

    pub fn footer(&self) -> Option<&[u8]> {
        (self.end == self.data.len() - 40).then(|| &self.data[self.end..])
    }

    pub fn from_bytes(data: Rc<[u8]>, address: PAddr, root: bool, spec: Spec) -> Result<Self> {
        let flags = u16le(&data, 32);
        let level = u16le(&data, 34);
        let count = u32le(&data, 36) as usize;
        let toc = 56 + u16le(&data, 40) as usize;
        let size = u16le(&data, 42) as usize;
        let keys = toc + size;
        let end = data.len() - if root { 40 } else { 0 };
        let layout = spec
            .fixed
            .map(|(key, val)| (key, if level == 0 { val } else { 8 }));
        require(
            u32le(&data, 24) & 0xffff0000 == spec.storage
                && u32le(&data, 28) == spec.subtype
                && flags & !7 == 0
                && (flags & 1 != 0) == root
                && (flags & 2 != 0) == (level == 0)
                && (flags & 4 != 0) == layout.is_some()
                && level < 32
                && keys <= end
                && count <= size / if layout.is_some() { 4 } else { 8 }
                && (level == 0 || count > 0),
            "invalid B-tree node header",
        )?;
        if root {
            require(
                u32le(&data, end + 4) == BLOCK as u32,
                "B-tree footer node size",
            )?;
        }
        Ok(Self {
            address,
            oid: Oid(u64le(&data, 8)),
            xid: Xid(u64le(&data, 16)),
            level,
            total: root.then(|| u64le(&data, end + 24)),
            toc,
            keys,
            end,
            count,
            layout,
            data,
        })
    }

    pub fn read(disk: &mut Disk, address: PAddr, root: bool, spec: Spec) -> Result<Self> {
        let data = disk.object(address, if root { 2 } else { 3 })?;
        Self::from_bytes(data, address, root, spec)
    }

    pub fn entry(&self, i: usize) -> Result<Record<'_>> {
        let (width, key_len, val_len, val_offset) = if let Some((k, v)) = self.layout {
            (4, k, v, 2)
        } else {
            (
                8,
                u16le(&self.data, self.toc + i * 8 + 2) as usize,
                u16le(&self.data, self.toc + i * 8 + 6) as usize,
                4,
            )
        };
        let pos = self.toc + i * width;
        let k = self.keys + u16le(&self.data, pos) as usize;
        let raw_v_off = u16le(&self.data, pos + val_offset);
        if raw_v_off == 0xffff && self.level == 0 {
            // BTOFF_INVALID ghost value (used by APFS free-queue trees for count == 1).
            require(key_len >= 8 && k + key_len <= self.end, "invalid ghost B-tree key bounds")?;
            return Ok((&self.data[k..k + key_len], &[]));
        }
        let v = self
            .end
            .checked_sub(raw_v_off as usize)
            .ok_or("invalid B-tree value offset")?;
        require(
            key_len >= 8
                && k + key_len <= v
                && v + val_len <= self.end
                && (self.level == 0 || val_len == 8),
            "invalid B-tree record bounds",
        )?;
        Ok((&self.data[k..k + key_len], &self.data[v..v + val_len]))
    }

    pub fn bound(&self, key: &[u8], cmp: Compare, upper: bool) -> Result<usize> {
        let mut low = 0;
        let mut high = self.count;
        while low < high {
            let mid = (low + high) / 2;
            let order = cmp(self.entry(mid)?.0, key);
            if order.is_lt() || (upper && order.is_eq()) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }
}

#[derive(Clone, Copy)]
pub struct Spec {
    pub subtype: u32,
    pub storage: u32,
    pub fixed: Option<(usize, usize)>,
}

#[derive(Clone, Copy, Debug)]
pub struct Mapping {
    pub xid: Xid,
    pub flags: u32,
    pub address: PAddr,
    size: u32,
}

impl Mapping {
    pub fn address(self) -> Result<Option<PAddr>> {
        require(self.size == BLOCK as u32, "unsupported omap mapping size")?;
        if self.flags & 1 != 0 {
            return Ok(None);
        }
        require(
            self.flags & 4 == 0,
            "encrypted omap mapping (OMAP_VAL_ENCRYPTED)",
        )?;
        require(self.flags == 0, "unsupported omap mapping flags")?;
        Ok(Some(self.address))
    }
}

pub fn pair_key(a: u64, b: u64) -> [u8; 16] {
    let mut key = [0; 16];
    key[..8].copy_from_slice(&a.to_le_bytes());
    key[8..].copy_from_slice(&b.to_le_bytes());
    key
}

pub fn mapping(disk: &mut Disk, root: PAddr, oid: Oid, xid: Xid) -> Result<Option<Mapping>> {
    let mut address = root;
    let spec = Spec {
        subtype: 11,
        storage: 0x40000000,
        fixed: Some((16, 16)),
    };
    let search = pair_key(oid.0, xid.0);
    let mut parent: Option<(u16, Xid)> = None;
    loop {
        let node = Node::read(disk, address, parent.is_none(), spec)?;
        require(
            node.oid.0 == address.0
                && parent.is_none_or(|(level, xid)| node.level + 1 == level && node.xid <= xid),
            "omap node identity or level",
        )?;
        let n = node.bound(&search, pair, true)?;
        if n == 0 {
            return Ok(None);
        }
        let (key, value) = node.entry(n - 1)?;
        if node.level != 0 {
            address = PAddr(u64le(value, 0));
            parent = Some((node.level, node.xid));
            continue;
        }
        return Ok((u64le(key, 0) == oid.0).then(|| Mapping {
            xid: Xid(u64le(key, 8)),
            flags: u32le(value, 0),
            size: u32le(value, 4),
            address: PAddr(u64le(value, 8)),
        }));
    }
}

pub fn omap_header(disk: &mut Disk, address: PAddr) -> Result<Rc<[u8]>> {
    let data = disk.object(address, 11)?;
    require(
        u64le(&data, 8) == address.0
            && u32le(&data, 24) == 0x4000000b
            && u32le(&data, 40) == 0x40000002,
        "unsupported omap layout",
    )?;
    let flags = u32le(&data, 32);
    if flags & !1 != 0 || u64le(&data, 72) != 0 || u64le(&data, 80) != 0 {
        return Err(format!(
            "omap delete/revert or unsupported flags {flags:#x}"
        ));
    }
    Ok(data)
}

pub fn prefix(key: &[u8]) -> (u64, u64) {
    let raw = u64le(key, 0);
    (raw & ID_MASK, raw >> 60)
}

pub fn record_key(id: u64, kind: u64) -> [u8; 8] {
    (id | (kind << 60)).to_le_bytes()
}

pub fn by_prefix(a: &[u8], b: &[u8]) -> Ordering {
    prefix(a).cmp(&prefix(b))
}

pub fn by_hash(a: &[u8], b: &[u8]) -> Ordering {
    by_prefix(a, b).then_with(|| {
        a.get(8..12)
            .map(|bytes| u32le(bytes, 0) >> 10)
            .cmp(&b.get(8..12).map(|bytes| u32le(bytes, 0) >> 10))
    })
}

#[derive(Clone, Copy)]
pub struct Tree {
    pub root: Oid,
    pub xid: Xid,
    pub omap: Option<PAddr>,
    pub spec: Spec,
}

impl Tree {
    pub fn node(self, disk: &mut Disk, oid: Oid, level: Option<u16>) -> Result<Node> {
        let (address, mapped_xid) = if let Some(omap) = self.omap {
            let m = mapping(disk, omap, oid, self.xid)?
                .ok_or_else(|| format!("unmapped oid {} at xid {}", oid.0, self.xid.0))?;
            (
                m.address()?
                    .ok_or_else(|| format!("deleted oid {} at xid {}", oid.0, self.xid.0))?,
                Some(m.xid),
            )
        } else {
            (PAddr(oid.0), None)
        };
        let node = Node::read(disk, address, level.is_none(), self.spec)?;
        require(
            node.oid == oid
                && node.xid <= self.xid
                && mapped_xid.is_none_or(|xid| node.xid == xid)
                && level.is_none_or(|expected| node.level == expected),
            &format!(
                "B-tree node identity, level or mapping xid at block {:#x}",
                address.0
            ),
        )?;
        Ok(node)
    }

    pub fn root(self, disk: &mut Disk) -> Result<Node> {
        self.node(disk, self.root, None)
    }

    fn child(self, disk: &mut Disk, parent: &Node, value: &[u8]) -> Result<Node> {
        let bound = match self.omap {
            Some(_) => self.xid,
            None => parent.xid,
        };
        Self { xid: bound, ..self }.node(disk, Oid(u64le(value, 0)), Some(parent.level - 1))
    }

    pub fn walk(
        self,
        disk: &mut Disk,
        range: Option<KeyRange<'_>>,
        mut visit: impl FnMut(&[Node], Record<'_>) -> Result<()>,
    ) -> Result<()> {
        let root = self.root(disk)?;
        let mut path = vec![root];
        self.walk_node(disk, range, &mut path, &mut visit)
    }

    fn walk_node(
        self,
        disk: &mut Disk,
        range: Option<KeyRange<'_>>,
        path: &mut Vec<Node>,
        visit: &mut impl FnMut(&[Node], Record<'_>) -> Result<()>,
    ) -> Result<()> {
        let node = path.last().unwrap();
        let level = node.level;
        let (mut first, mut end) = (0, node.count);
        if let Some(range) = range {
            first = node.bound(range.low, range.compare, false)?;
            end = node.bound(range.high, range.compare, true)?;
            if level != 0 {
                first = first.saturating_sub(1);
            }
        }
        for i in first..end {
            let node = path.last().unwrap();
            let (key, value) = node.entry(i)?;
            if level == 0 {
                visit(path, (key, value))?;
                continue;
            }
            let child = self.child(disk, path.last().unwrap(), value)?;
            require(
                child.count != 0 && child.entry(0)?.0 == key,
                "B-tree child separator differs from first key",
            )?;
            path.push(child);
            self.walk_node(disk, range, path, visit)?;
            path.pop();
        }
        Ok(())
    }

    pub fn floor_key(
        self,
        disk: &mut Disk,
        key: &[u8],
        compare: Compare,
    ) -> Result<Option<Vec<u8>>> {
        let mut node = self.root(disk)?;
        loop {
            let index = node.bound(key, compare, true)?;
            if index == 0 {
                return Ok(None);
            }
            let (key, value) = node.entry(index - 1)?;
            if node.level == 0 {
                return Ok(Some(key.to_vec()));
            }
            node = self.child(disk, &node, value)?;
        }
    }
}

#[derive(Clone, Copy)]
pub struct KeyRange<'a> {
    pub low: &'a [u8],
    pub high: &'a [u8],
    pub compare: Compare,
}

impl<'a> KeyRange<'a> {
    pub fn one(key: &'a [u8], compare: Compare) -> Self {
        Self {
            low: key,
            high: key,
            compare,
        }
    }
}

pub fn by_journal_key(a: &[u8], b: &[u8]) -> Ordering {
    by_prefix(a, b).then_with(|| match prefix(a).1 {
        5 | 8 => a
            .get(8..16)
            .map(|bytes| u64le(bytes, 0))
            .cmp(&b.get(8..16).map(|bytes| u64le(bytes, 0))),
        4 => a.get(10..).cmp(&b.get(10..)),
        _ => Ordering::Equal,
    })
}

impl Tree {
    pub fn confirm(
        self,
        disk: &mut Disk,
        sought: &Node,
        compare: Compare,
    ) -> Result<Option<Vec<PAddr>>> {
        let root = self.root(disk)?;
        if sought.count == 0 {
            return Ok((root.address == sought.address).then(|| vec![root.address]));
        }
        let first = sought.entry(0)?.0;
        let mut path = Vec::new();
        if self.confirm_node(disk, root, sought, first, compare, &mut path)? {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    fn confirm_node(
        self,
        disk: &mut Disk,
        node: Node,
        sought: &Node,
        first: &[u8],
        compare: Compare,
        path: &mut Vec<PAddr>,
    ) -> Result<bool> {
        path.push(node.address);
        if node.address == sought.address {
            return Ok(true);
        }
        if node.level > sought.level {
            let start = node.bound(first, compare, false)?.saturating_sub(1);
            let end = node.bound(first, compare, true)?;
            for i in start..end {
                let (key, value) = node.entry(i)?;
                let child = self.child(disk, &node, value)?;
                require(
                    child.count != 0 && child.entry(0)?.0 == key,
                    "B-tree child separator differs from first key",
                )?;
                if self.confirm_node(disk, child, sought, first, compare, path)? {
                    return Ok(true);
                }
            }
        }
        path.pop();
        Ok(false)
    }

    pub fn successor(
        self,
        disk: &mut Disk,
        key: &[u8],
        compare: Compare,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let root = self.root(disk)?;
        self.successor_node(disk, root, key, compare)
    }

    fn successor_node(
        self,
        disk: &mut Disk,
        node: Node,
        key: &[u8],
        compare: Compare,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        let index = node.bound(key, compare, true)?;
        if node.level == 0 {
            if index == node.count {
                return Ok(None);
            }
            let (key, value) = node.entry(index)?;
            return Ok(Some((key.to_vec(), value.to_vec())));
        }
        for i in index.saturating_sub(1)..(index + 1).min(node.count) {
            let (_, value) = node.entry(i)?;
            let child = self.child(disk, &node, value)?;
            if let Some(record) = self.successor_node(disk, child, key, compare)? {
                return Ok(Some(record));
            }
        }
        Ok(None)
    }
}
