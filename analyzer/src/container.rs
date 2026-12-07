use crate::disk::*;
use crate::tree::{mapping, omap_header};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone, Debug)]
pub struct CheckpointEntry {
    pub o_type: u32,
    pub o_subtype: u32,
    pub size: u32,
    pub fs_oid: u64,
    pub oid: Oid,
    pub paddr: PAddr,
}

pub struct Container {
    pub disk: Disk,
    pub nx: Rc<[u8]>,
    pub checkpoint: PAddr,
    pub volumes: Vec<Volume>,
    pub volume_oids: Vec<Oid>,
    pub omap_header_addr: PAddr,
    pub omap_root: PAddr,
    pub space: Vec<u8>,
    pub checkpoint_objects: HashMap<Oid, Vec<u8>>,
    pub checkpoint_entries: Vec<CheckpointEntry>,
    pub newer: Vec<NewerBlock>,
}

/// A checkpoint block from a later transaction than the checkpoint in use.
pub struct NewerBlock {
    pub block: PAddr,
    pub xid: Xid,
    pub reason: String,
}

#[derive(Clone)]
pub struct Volume {
    pub data: Rc<[u8]>,
    pub omap: PAddr,
    pub name: String,
    pub xid: Xid,
}

impl Volume {
    pub fn load(data: Rc<[u8]>, xid: Xid, omap: PAddr) -> Result<Self> {
        require(&data[32..36] == b"APSB", "missing APSB signature")?;
        let name =
            String::from_utf8_lossy(data[704..960].split(|b| *b == 0).next().unwrap()).into_owned();
        if u64le(&data, 264) & 1 == 0 {
            return Err(format!(
                "volume {name:?} encrypted (APFS_FS_UNENCRYPTED unset)"
            ));
        }
        if u64le(&data, 976) != 0 {
            return Err(format!(
                "volume {name:?} has an encryption rolling state (apfs_er_state_oid)"
            ));
        }
        let unsupported = u64le(&data, 56) & !0xf;
        if unsupported != 0 {
            let reason = if unsupported & 0x20 != 0 {
                "APFS_INCOMPAT_SEALED_VOLUME"
            } else {
                "unknown APFS incompatible feature"
            };
            return Err(format!("volume {name:?}: {reason}, bits {unsupported:#x}"));
        }
        require(
            u32le(&data, 116) == 2,
            "unsupported filesystem root tree type",
        )?;
        Ok(Self {
            data,
            omap,
            name,
            xid,
        })
    }

    pub fn features(&self) -> u64 {
        u64le(&self.data, 56)
    }
}

impl Container {
    pub fn open(path: &str) -> Result<Self> {
        Self::open_mode(path, false)
    }

    pub fn open_rw(path: &str) -> Result<Self> {
        Self::open_mode(path, true)
    }

    fn open_mode(path: &str, write: bool) -> Result<Self> {
        let (mut disk, locator) = if write {
            Disk::open_rw(path)?
        } else {
            Disk::open(path)?
        };
        let Checkpoint {
            address: checkpoint,
            nx,
            objects,
            entries,
            newer,
        } = select(&mut disk, &locator)?;
        let xid = Xid(u64le(&nx, 16));
        let space = objects
            .get(&Oid(u64le(&nx, 152)))
            .ok_or("missing checkpoint space manager")?
            .clone();
        require(
            u32le(&space, 24) == 0x80000005,
            "checkpoint space manager type",
        )?;
        let reaper = objects
            .get(&Oid(u64le(&nx, 168)))
            .ok_or("missing checkpoint reaper")?;
        check_reaper(reaper, &objects)?;
        require(u32le(&nx, 180) <= 100, "invalid container volume count")?;
        let omap_header_addr = PAddr(u64le(&nx, 160));
        let map_header = omap_header(&mut disk, omap_header_addr)?;
        let omap = PAddr(u64le(&map_header, 48));
        let mut volumes = Vec::new();
        let mut volume_oids = Vec::new();
        for id in nx[184..984]
            .chunks_exact(8)
            .map(|b| Oid(u64le(b, 0)))
            .filter(|id| id.0 != 0)
        {
            let m = mapping(&mut disk, omap, id, xid)?.ok_or("unmapped volume superblock")?;
            let address = m.address()?.ok_or("deleted volume superblock")?;
            let data = disk.object(address, 13)?;
            require(
                u32le(&data, 24) == 13 && u64le(&data, 8) == id.0 && u64le(&data, 16) == m.xid.0,
                "volume omap identity",
            )?;
            volumes.push(Volume::load(data, xid, PAddr(0))?);
            volume_oids.push(id);
        }
        Ok(Self {
            disk,
            nx,
            checkpoint,
            volumes,
            volume_oids,
            omap_header_addr,
            omap_root: omap,
            space,
            checkpoint_objects: objects,
            checkpoint_entries: entries,
            newer,
        })
    }
}

type Objects = HashMap<Oid, Vec<u8>>;

struct Checkpoint {
    address: PAddr,
    nx: Rc<[u8]>,
    objects: Objects,
    entries: Vec<CheckpointEntry>,
    newer: Vec<NewerBlock>,
}

const NX_SUPERBLOCK: u32 = 0x80000001;
const CHECKPOINT_MAP: u32 = 0x4000000c;

fn select(disk: &mut Disk, locator: &[u8]) -> Result<Checkpoint> {
    let count = u64::from(u32le(locator, 104));
    let base = u64le(locator, 112);
    require(
        count & 0x80000000 == 0,
        "unsupported checkpoint descriptor tree",
    )?;
    require(
        base > 0 && count > 0 && count <= 8192 && base < disk.blocks && count <= disk.blocks - base,
        "invalid checkpoint descriptor ring",
    )?;
    let mut candidates = Vec::new();
    for block in base..base + count {
        let data = disk.raw(PAddr(block))?;
        if &data[32..36] == b"NXSB"
            && u32le(&data, 24) == NX_SUPERBLOCK
            && data[72..88] == locator[72..88]
            && data[104..128] == locator[104..128]
            && u64le(&data, 8) == 1
            && u32le(&data, 36) == BLOCK as u32
            && u64le(&data, 40) == disk.blocks
            && check(&data, PAddr(block)).is_ok()
        {
            candidates.push((u64le(&data, 16), PAddr(block)));
        }
    }
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    let mut failure = check(locator, PAddr(0))
        .err()
        .unwrap_or_else(|| "no checksummed NXSB in descriptor ring".to_owned());
    let mut rejected = HashMap::new();
    for (xid, address) in candidates {
        let nx = disk.object(address, 1)?;
        let flags = u64le(&nx, 64);
        if flags != 2 {
            let reason = if flags & 0x100 != 0 {
                "NX_INCOMPAT_FUSION"
            } else if flags & 1 != 0 {
                "NX_INCOMPAT_VERSION1"
            } else {
                "unknown NX incompatible feature"
            };
            return Err(format!("{reason}, flags {flags:#x}"));
        }
        match checkpoint_objects(disk, &nx, address, xid) {
            Ok((objects, entries)) => {
                let mut newer = newer_blocks(disk, locator, Xid(xid), &rejected)?;
                newer.extend(newer_data(disk, &nx, Xid(xid))?);
                return Ok(Checkpoint {
                    address,
                    nx,
                    objects,
                    entries,
                    newer,
                });
            }
            Err(reason) => {
                failure = format!("checkpoint xid {xid}: {reason}");
                rejected.insert(address, failure.clone());
            }
        }
    }
    Err(failure)
}

fn newer_blocks(
    disk: &mut Disk,
    locator: &[u8],
    selected: Xid,
    rejected: &HashMap<PAddr, String>,
) -> Result<Vec<NewerBlock>> {
    let base = u64le(locator, 112);
    let ring = base..base + u64::from(u32le(locator, 104));
    let mut newer = Vec::new();
    for block in std::iter::once(0).chain(ring).map(PAddr) {
        let data = disk.raw(block)?;
        let xid = Xid(u64le(&data, 16));
        let kind = u32le(&data, 24);
        let superblock = &data[32..36] == b"NXSB" || kind == NX_SUPERBLOCK;
        if xid <= selected || !(superblock || kind == CHECKPOINT_MAP) {
            continue;
        }
        let reason = rejected
            .get(&block)
            .cloned()
            .or_else(|| check(&data, block).err())
            .unwrap_or_else(|| "no usable superblock for this checkpoint".to_owned());
        newer.push(NewerBlock { block, xid, reason });
    }
    Ok(newer)
}

fn newer_data(disk: &mut Disk, nx: &[u8], selected: Xid) -> Result<Vec<NewerBlock>> {
    const CHUNK: u64 = 1024;
    let end = u64le(nx, 120) + u64::from(u32le(nx, 108));
    let mut newer = Vec::new();
    let mut base = u64le(nx, 120);
    while base < end {
        let count = CHUNK.min(end - base);
        let chunk = disk.scan(PAddr(base), count)?;
        for (block, data) in (base..).map(PAddr).zip(chunk.chunks_exact(BLOCK as usize)) {
            let xid = Xid(u64le(data, 16));
            if xid > selected && check(data, block).is_ok() {
                let reason = "checkpoint data without a usable superblock".to_owned();
                newer.push(NewerBlock { block, xid, reason });
            }
        }
        base += count;
    }
    Ok(newer)
}

fn checkpoint_objects(
    disk: &mut Disk,
    nx: &[u8],
    address: PAddr,
    xid: u64,
) -> Result<(Objects, Vec<CheckpointEntry>)> {
    let count = u64::from(u32le(nx, 104));
    let base = u64le(nx, 112);
    let index = u64::from(u32le(nx, 136));
    let length = u64::from(u32le(nx, 140));
    let data_count = u64::from(u32le(nx, 108));
    let data_base = u64le(nx, 120);
    let data_index = u64::from(u32le(nx, 144));
    let data_length = u64::from(u32le(nx, 148));
    require(
        index < count
            && (2..=count).contains(&length)
            && address.0 == base + (index + length - 1) % count
            && data_base > 0
            && data_base < disk.blocks
            && data_count <= disk.blocks - data_base
            && data_count < 0x80000000
            && data_index < data_count
            && data_length > 0
            && data_length <= data_count
            && data_length <= 8192,
        "invalid checkpoint ring geometry",
    )?;
    let mut objects = HashMap::new();
    let mut entries = Vec::new();
    let mut identities = HashSet::new();
    let mut occupied = HashSet::new();
    for i in 0..length - 1 {
        let at = PAddr(base + (index + i) % count);
        let map = disk.object(at, 12)?;
        let count = u32le(&map, 36) as usize;
        require(
            u32le(&map, 24) == CHECKPOINT_MAP
                && u64le(&map, 8) == at.0
                && u64le(&map, 16) == xid
                && u32le(&map, 32) == u32::from(i == length - 2)
                && count <= (map.len() - 40) / 40,
            "invalid checkpoint map",
        )?;
        for entry in map[40..40 + count * 40].chunks_exact(40) {
            let size = u64::from(u32le(entry, 8));
            let volume = u64le(entry, 16);
            let oid = Oid(u64le(entry, 24));
            let paddr = PAddr(u64le(entry, 32));
            require(
                size > 0
                    && size % BLOCK == 0
                    && paddr.0 >= data_base
                    && paddr.0 < data_base + data_count
                    && size / BLOCK <= data_base + data_count - paddr.0
                    && identities.insert((volume, oid)),
                "invalid checkpoint object mapping",
            )?;
            let delta = (paddr.0 - data_base + data_count - data_index) % data_count;
            let span = size / BLOCK;
            require(
                delta < data_length
                    && span <= data_length - delta
                    && (delta..delta + span).all(|b| occupied.insert(b)),
                "checkpoint object outside data ring or overlapping",
            )?;
            let data = disk
                .span(paddr, span)
                .map_err(|e| format!("checkpoint data: {e}"))?;
            check(&data, paddr)?;
            require(
                u64le(&data, 8) == oid.0 && u64le(&data, 16) == xid && data[24..32] == entry[..8],
                "checkpoint object identity",
            )?;
            if volume == 0 {
                objects.insert(oid, data);
            }
            entries.push(CheckpointEntry {
                o_type: u32le(entry, 0),
                o_subtype: u32le(entry, 4),
                size: size as u32,
                fs_oid: volume,
                oid,
                paddr,
            });
        }
    }
    for (offset, kind) in [(152, 0x80000005), (168, 0x80000011)] {
        require(
            objects
                .get(&Oid(u64le(nx, offset)))
                .is_some_and(|b| u32le(b, 24) == kind),
            "missing required checkpoint object",
        )?;
    }
    Ok((objects, entries))
}

fn check_reaper(data: &[u8], objects: &Objects) -> Result<()> {
    require(
        u32le(data, 24) == 0x80000011 && u32le(data, 64) == 1,
        "reaper job in flight or unsupported reaper state",
    )?;
    let mut next = Oid(u64le(data, 48));
    let mut seen = HashSet::new();
    let mut last = Oid(0);
    while next.0 != 0 {
        require(seen.insert(next), "reaper list cycle")?;
        let page = objects.get(&next).ok_or("unmapped reaper list")?;
        require(
            u32le(page, 24) == 0x80000012 && u32le(page, 48) == 0,
            "reaper job in flight",
        )?;
        last = next;
        next = Oid(u64le(page, 32));
    }
    require(
        last.0 == u64le(data, 56) && seen.len() == u32le(data, 68) as usize,
        "inconsistent reaper list",
    )
}
