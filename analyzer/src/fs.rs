use crate::container::Volume;
use crate::disk::*;
use crate::names;
use crate::tree::*;
use std::collections::{BTreeMap, BTreeSet};

pub const DIRECTORY: u16 = 0x4000;
const REGULAR: u16 = 0x8000;
const DIR_STATS: u64 = 0x2 | 0x4;
const COW_EXEMPT: u64 = 0x400000;

#[derive(Clone)]
pub struct View {
    pub volume: Volume,
    pub name: String,
    pub extentref: PAddr,
    pub live: bool,
}

impl View {
    pub fn tree(&self) -> Tree {
        Tree {
            root: Oid(u64le(&self.volume.data, 136)),
            xid: self.volume.xid,
            omap: Some(self.volume.omap),
            spec: Spec {
                subtype: 14,
                storage: 0,
                fixed: None,
            },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Extent {
    pub logical: u64,
    pub paddr: PAddr,
    pub length: u64,
}

pub struct FileVersion {
    pub inode: u64,
    pub private: u64,
    pub size: u64,
    pub mtime: i64,
    pub extents: Vec<Extent>,
    pub nodes: BTreeSet<PAddr>,
    pub deleted: BTreeMap<PAddr, BTreeSet<Vec<u8>>>,
    pub refusals: BTreeSet<String>,
}

impl FileVersion {
    pub fn same(&self, other: &Self) -> bool {
        self.inode == other.inode
            && self.private == other.private
            && self.size == other.size
            && self.mtime == other.mtime
            && self.extents == other.extents
    }

    pub fn blocks(&self) -> u64 {
        self.extents
            .iter()
            .filter(|e| e.paddr.0 != 0)
            .map(|e| e.length.div_ceil(BLOCK))
            .sum()
    }

    fn record(&mut self, path: &[Node], key: &[u8]) {
        self.nodes.extend(path.iter().map(|node| node.address));
        self.delete(path.last().unwrap().address, key.to_vec());
    }

    fn delete(&mut self, leaf: PAddr, key: Vec<u8>) {
        self.deleted.entry(leaf).or_default().insert(key);
    }
}

pub fn name_bytes(bytes: &[u8], length: usize) -> Result<&str> {
    require(
        length >= 2
            && bytes.len() == length
            && bytes.last() == Some(&0)
            && !bytes[..length - 1].contains(&0),
        "invalid APFS name length or terminator",
    )?;
    std::str::from_utf8(&bytes[..length - 1]).map_err(|_| "invalid UTF-8 APFS name".into())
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

#[derive(Clone, Copy)]
enum Lookup<'a> {
    Name(&'a str),
    Backup,
}

struct DirectoryEntry {
    inode: u64,
    key: Vec<u8>,
    path: Vec<PAddr>,
}

fn directory(
    disk: &mut Disk,
    view: &View,
    id: u64,
    lookup: Lookup<'_>,
) -> Result<Option<DirectoryEntry>> {
    let hashed = view.volume.features() & 9 != 0;
    let fold = view.volume.features() & 1 != 0;
    let target = match lookup {
        Lookup::Name(name) => Some(names::key(name, fold, hashed)),
        Lookup::Backup => None,
    };
    let base = record_key(id, 9);
    let mut hash_key = base.to_vec();
    let mut range = KeyRange::one(&base, by_prefix);
    if let Some(name) = target.as_ref().filter(|_| hashed) {
        hash_key.extend_from_slice(&names::hash(name).to_le_bytes());
        range = KeyRange::one(&hash_key, by_hash);
    }
    let mut result = None;
    view.tree().walk(disk, Some(range), |path, (key, value)| {
        let name = drec_name(key, hashed)?;
        require(value.len() >= 18, "short directory entry")?;
        let matches = match &target {
            Some(target) => names::key(name, fold, hashed) == *target,
            None => {
                (name.ends_with(".backup") || name.ends_with(".previous"))
                    && u16le(value, 16) & 0xf == 4
            }
        };
        if matches {
            require(result.is_none(), "ambiguous directory match")?;
            let inode = u64le(value, 0);
            require(inode > 0 && inode <= ID_MASK, "invalid directory inode")?;
            result = Some(DirectoryEntry {
                inode,
                key: key.to_vec(),
                path: path.iter().map(|node| node.address).collect(),
            });
        }
        Ok(())
    })?;
    Ok(result)
}

struct Inode {
    value: Vec<u8>,
    path: Vec<PAddr>,
}

impl Inode {
    fn mode(&self) -> u16 {
        u16le(&self.value, 80) & 0xf000
    }
}

fn inode(disk: &mut Disk, view: &View, id: u64) -> Result<Inode> {
    let mut result = None;
    records(disk, view, id, 3, |path, (key, value)| {
        require(
            result.is_none() && key.len() == 8 && value.len() >= 92,
            "invalid or duplicate inode record",
        )?;
        result = Some(Inode {
            value: value.to_vec(),
            path: path.iter().map(|node| node.address).collect(),
        });
        Ok(())
    })?;
    result.ok_or_else(|| format!("missing inode {id}"))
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

fn stream_size(mut fields: &[u8]) -> Result<Option<u64>> {
    if fields.is_empty() {
        return Ok(None);
    }
    require(fields.len() >= 4, "short inode extended fields")?;
    let n = u16le(fields, 0) as usize;
    require(
        4 + n * 4 <= fields.len(),
        "inode extended field table bounds",
    )?;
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

pub fn find(
    disk: &mut Disk,
    view: &View,
    parts: &[&str],
    suffix: bool,
    plan: bool,
) -> Result<Option<FileVersion>> {
    let mut parent = 2;
    if suffix {
        let Some(entry) = directory(disk, view, parent, Lookup::Backup)? else {
            return Ok(None);
        };
        parent = entry.inode;
    }
    let mut ancestors = vec![2];
    let mut current = inode(disk, view, parent)?;
    for (i, name) in parts.iter().enumerate() {
        if current.mode() != DIRECTORY {
            return Ok(None);
        }
        let Some(entry) = directory(disk, view, parent, Lookup::Name(name))? else {
            return Ok(None);
        };
        if ancestors.last() != Some(&parent) {
            ancestors.push(parent);
        }
        if i == parts.len() - 1 {
            return file(disk, view, current, entry, &ancestors, plan).map(Some);
        }
        parent = entry.inode;
        current = inode(disk, view, parent)?;
    }
    Err("empty path".into())
}

fn file(
    disk: &mut Disk,
    view: &View,
    parent: Inode,
    entry: DirectoryEntry,
    ancestors: &[u64],
    plan: bool,
) -> Result<FileVersion> {
    let id = entry.inode;
    let inode = inode(disk, view, id)?;
    let raw = &inode.value;
    let private = u64le(raw, 8);
    let compressed = u32le(raw, 68) & 0x20 != 0;
    let stream = stream_size(&raw[92..])?;
    let size = if compressed {
        u64le(raw, 84)
    } else {
        stream.unwrap_or(0)
    };
    let nodes = parent
        .path
        .into_iter()
        .chain(entry.path.iter().copied())
        .chain(inode.path.iter().copied())
        .collect();
    let mut result = FileVersion {
        inode: id,
        private,
        size,
        mtime: u64le(raw, 24) as i64,
        extents: Vec::new(),
        nodes,
        deleted: BTreeMap::new(),
        refusals: BTreeSet::new(),
    };
    result.delete(*entry.path.last().unwrap(), entry.key);
    result.delete(*inode.path.last().unwrap(), record_key(id, 3).to_vec());
    if inode.mode() != REGULAR {
        result
            .refusals
            .insert("target is not a regular file".into());
        return Ok(result);
    }
    for (flag, reason) in [
        (u32le(raw, 56) != 1, "hard link"),
        (compressed, "compressed inode"),
        (u64le(raw, 48) & DIR_STATS != 0, "DIR_STATS target inode"),
        (
            u64le(raw, 48) & COW_EXEMPT != 0,
            "snapshot COW-exempt inode",
        ),
    ] {
        if flag {
            result.refusals.insert(reason.into());
        }
    }
    if stream.is_some() {
        load_extents(disk, view, &mut result)?;
    }
    if plan {
        inspect_records(disk, view, ancestors, stream.is_some(), &mut result)?;
    }
    Ok(result)
}

fn load_extents(disk: &mut Disk, view: &View, result: &mut FileVersion) -> Result<()> {
    let private = result.private;
    require(
        private > 0 && private <= ID_MASK,
        "invalid private stream ID",
    )?;
    let blocks = disk.blocks;
    records(disk, view, private, 8, |path, (key, value)| {
        require(
            key.len() == 16 && value.len() == 24,
            "invalid file extent record",
        )?;
        let length = u64le(value, 0) & ((1 << 56) - 1);
        let logical = u64le(key, 8);
        let paddr = PAddr(u64le(value, 8));
        require(
            length > 0
                && logical.checked_add(length).is_some()
                && paddr.0 < blocks
                && (paddr.0 == 0 || length.div_ceil(BLOCK) <= blocks - paddr.0)
                && result
                    .extents
                    .last()
                    .is_none_or(|last| last.logical + last.length <= logical),
            "invalid or overlapping file extent",
        )?;
        result.extents.push(Extent {
            logical,
            paddr,
            length,
        });
        result.record(path, key);
        Ok(())
    })
}

fn inspect_records(
    disk: &mut Disk,
    view: &View,
    ancestors: &[u64],
    has_stream: bool,
    result: &mut FileVersion,
) -> Result<()> {
    if has_stream {
        records(disk, view, result.private, 6, |path, (key, val)| {
            require(
                key.len() == 8 && val.len() == 4,
                "invalid data stream reference",
            )?;
            if u32le(val, 0) != 1 {
                result.refusals.insert("clone-shared data stream".into());
            }
            result.record(path, key);
            Ok(())
        })?;
    }
    records(disk, view, result.inode, 4, |path, (key, val)| {
        require(key.len() >= 10 && val.len() >= 4, "invalid xattr record")?;
        let name = name_bytes(&key[10..], u16le(key, 8) as usize)?;
        if u16le(val, 0) & 1 != 0 {
            result
                .refusals
                .insert(format!("stream-backed xattr {name}"));
        }
        if name == "com.apple.decmpfs" {
            result.refusals.insert("compressed xattr".into());
        }
        result.record(path, key);
        Ok(())
    })?;
    for kind in [5, 12] {
        records(disk, view, result.inode, kind, |_, _| {
            result.refusals.insert("hard link sibling record".into());
            Ok(())
        })?;
    }
    for id in ancestors {
        records(disk, view, *id, 3, |_, (_, val)| {
            require(val.len() >= 92, "short ancestor inode")?;
            if u64le(val, 48) & DIR_STATS != 0 {
                result.refusals.insert(format!("DIR_STATS ancestor {id}"));
            }
            Ok(())
        })?;
        records(disk, view, *id, 10, |_, _| {
            result
                .refusals
                .insert(format!("DIR_STATS record for ancestor {id}"));
            Ok(())
        })?;
    }
    Ok(())
}
