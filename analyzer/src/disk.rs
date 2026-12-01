use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, Metadata};
use std::os::unix::fs::FileExt;
use std::os::unix::fs::FileTypeExt;
use std::rc::Rc;

pub type Result<T> = std::result::Result<T, String>;
pub const BLOCK: u64 = 4096;
pub const ID_MASK: u64 = (1 << 60) - 1;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PAddr(pub u64);
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Oid(pub u64);
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Xid(pub u64);
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BlockNum(pub u64);

pub fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes(b[i..i + 2].try_into().unwrap())
}
pub fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
pub fn u64le(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

pub fn require(ok: bool, reason: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(reason.into())
    }
}

pub fn fletcher(b: &[u8]) -> u64 {
    const MOD: u64 = u32::MAX as u64;
    let mut a = 0;
    let mut s = 0;
    for word in b[8..].chunks_exact(4) {
        a += u64::from(u32le(word, 0));
        s += a;
        if s > (1 << 62) {
            a %= MOD;
            s %= MOD;
        }
    }
    let lo = MOD - (a % MOD + s % MOD) % MOD;
    let hi = MOD - (a % MOD + lo) % MOD;
    (hi << 32) | lo
}

pub struct Disk {
    file: File,
    pub device: bool,
    pub offset: u64,
    pub blocks: u64,
    pub reads: u64,
    pub locator_bytes: u64,
    cache: HashMap<BlockNum, Rc<[u8]>>,
    lru: VecDeque<BlockNum>,
    verified: HashSet<BlockNum>,
}

impl Disk {
    pub fn open(path: &str) -> Result<(Self, Vec<u8>)> {
        let meta = std::fs::metadata(path).map_err(|e| format!("stat image: {e}"))?;
        require(
            readable(&meta),
            "image must be a regular file or a raw disk device",
        )?;
        let file = File::open(path).map_err(|e| format!("open image: {e}"))?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        require(
            readable(&meta),
            "image must be a regular file or a raw disk device",
        )?;
        let (offset, nx, locator_bytes) = locate(&file, length(&meta))?;
        let disk = Self {
            file,
            device: !meta.is_file(),
            offset,
            blocks: u64le(&nx, 40),
            reads: 0,
            locator_bytes,
            cache: HashMap::new(),
            lru: VecDeque::new(),
            verified: HashSet::new(),
        };
        Ok((disk, nx))
    }

    pub fn raw(&mut self, address: PAddr) -> Result<Rc<[u8]>> {
        let key = BlockNum(address.0);
        if let Some(data) = self.cache.get(&key) {
            self.lru.retain(|n| *n != key);
            self.lru.push_back(key);
            return Ok(data.clone());
        }
        let data: Rc<[u8]> = self.span(address, 1)?.into();
        if self.lru.len() == 512 {
            let evicted = self.lru.pop_front().unwrap();
            self.cache.remove(&evicted);
            self.verified.remove(&evicted);
        }
        self.lru.push_back(key);
        self.cache.insert(key, data.clone());
        Ok(data)
    }

    pub fn span(&mut self, address: PAddr, count: u64) -> Result<Vec<u8>> {
        let data = self.scan(address, count)?;
        self.reads += count;
        Ok(data)
    }

    /// Reads without counting toward `blocks_read`, which measures the lookup.
    pub fn scan(&mut self, address: PAddr, count: u64) -> Result<Vec<u8>> {
        require(
            count > 0
                && count <= 8192
                && address.0 < self.blocks
                && count <= self.blocks - address.0,
            "block range outside container or read limit",
        )?;
        let mut data = vec![0; (count * BLOCK) as usize];
        self.file
            .read_exact_at(&mut data, self.offset + address.0 * BLOCK)
            .map_err(|e| format!("read block {:#x}: {e}", address.0))?;
        Ok(data)
    }

    pub fn object(&mut self, address: PAddr, kind: u32) -> Result<Rc<[u8]>> {
        let data = self.raw(address)?;
        let key = BlockNum(address.0);
        if !self.verified.contains(&key) {
            check(&data, address)?;
            self.verified.insert(key);
        }
        if u32le(&data, 24) & 0xffff != kind {
            return Err(format!(
                "expected object type {kind} at block {:#x}",
                address.0
            ));
        }
        Ok(data)
    }
}

fn readable(meta: &Metadata) -> bool {
    meta.is_file() || meta.file_type().is_char_device()
}

fn length(meta: &Metadata) -> u64 {
    if meta.is_file() {
        return meta.len();
    }
    i64::MAX as u64
}

pub fn check(data: &[u8], address: PAddr) -> Result<()> {
    if u64le(data, 0) != fletcher(data) {
        return Err(format!(
            "Fletcher-64 checksum mismatch at block {:#x}",
            address.0
        ));
    }
    Ok(())
}

fn locate(file: &File, length: u64) -> Result<(u64, Vec<u8>, u64)> {
    const CHUNK: u64 = 1 << 20;
    let scan = length.min(1 << 30);
    require(length >= BLOCK, "image too short for an APFS container")?;
    let mut bytes_read = 0;
    if let Some(nx) = locator_at(file, 0, length, &mut bytes_read, true)? {
        return Ok((0, nx, bytes_read));
    }
    for sector in [512, 4096] {
        let mut found = None;
        for (offset, limit) in gpt_partitions(file, length, sector, &mut bytes_read)? {
            let Some(nx) = locator_at(file, offset, limit, &mut bytes_read, true)? else {
                continue;
            };
            require(found.is_none(), "more than one APFS partition")?;
            found = Some((offset, nx));
        }
        if let Some((offset, nx)) = found {
            return Ok((offset, nx, bytes_read));
        }
    }
    let mut buf = vec![0; CHUNK as usize];
    for base in (0..scan).step_by(CHUNK as usize) {
        let size = CHUNK.min(scan - base) as usize;
        file.read_exact_at(&mut buf[..size], base)
            .map_err(|e| e.to_string())?;
        bytes_read += size as u64;
        for (i, sector) in buf[..size].chunks_exact(512).enumerate() {
            if &sector[32..36] != b"NXSB" {
                continue;
            }
            let offset = base + i as u64 * 512;
            if let Some(nx) = locator_at(file, offset, length, &mut bytes_read, false)? {
                return Ok((offset, nx, bytes_read));
            }
        }
    }
    Err("no valid APFS NXSB on a 512-byte scan of the first GiB".into())
}

fn locator_at(
    file: &File,
    offset: u64,
    limit: u64,
    bytes_read: &mut u64,
    known_start: bool,
) -> Result<Option<Vec<u8>>> {
    if offset > limit || limit - offset < BLOCK {
        return Ok(None);
    }
    let header = probe(file, offset, BLOCK, bytes_read)?;
    if &header[32..36] != b"NXSB" || u32le(&header, 24) != 0x80000001 || u64le(&header, 8) != 1 {
        return Ok(None);
    }
    let size = u32le(&header, 36);
    if size != BLOCK as u32 {
        if known_start {
            return Err(format!("unsupported NXSB block size {size}"));
        }
        return Ok(None);
    }
    let blocks = u64le(&header, 40);
    let held = (limit - offset) / BLOCK;
    if known_start && blocks > held {
        return Err(format!(
            "image holds {held} of the container's {blocks} blocks"
        ));
    }
    if blocks == 0 || blocks > held {
        return Ok(None);
    }
    if !known_start && check(&header, PAddr(0)).is_err() {
        return Ok(None);
    }
    Ok(Some(header))
}

fn probe(file: &File, at: u64, size: u64, bytes_read: &mut u64) -> Result<Vec<u8>> {
    let start = at / BLOCK * BLOCK;
    let wanted = (at - start + size) as usize;
    let mut data = vec![0; wanted.next_multiple_of(BLOCK as usize)];
    let mut filled = 0;
    while filled < wanted {
        let count = file
            .read_at(&mut data[filled..], start + filled as u64)
            .map_err(|e| format!("read image at byte {}: {e}", start + filled as u64))?;
        require(count > 0, "image ends inside a header")?;
        filled += count;
    }
    *bytes_read += size;
    Ok(data[(at - start) as usize..wanted].to_vec())
}

fn gpt_partitions(
    file: &File,
    length: u64,
    sector: u64,
    bytes_read: &mut u64,
) -> Result<Vec<(u64, u64)>> {
    const APFS_GUID: [u8; 16] = [
        0xef, 0x57, 0x34, 0x7c, 0x00, 0x00, 0xaa, 0x11, 0xaa, 0x11, 0x00, 0x30, 0x65, 0x43, 0xec,
        0xac,
    ];
    if length < sector * 2 {
        return Ok(Vec::new());
    }
    let header = probe(file, sector, sector, bytes_read)?;
    if &header[..8] != b"EFI PART" {
        return Ok(Vec::new());
    }
    let Some(table_at) = u64le(&header, 72).checked_mul(sector) else {
        return Ok(Vec::new());
    };
    let entries = u64::from(u32le(&header, 80));
    let width = u64::from(u32le(&header, 84));
    let size = entries * width;
    if !(128..=4096).contains(&width)
        || size > (1 << 20)
        || table_at > length
        || size > length - table_at
    {
        return Ok(Vec::new());
    }
    let table = probe(file, table_at, size, bytes_read)?;
    let mut result = Vec::new();
    for entry in table
        .chunks_exact(width as usize)
        .filter(|e| e[..16] == APFS_GUID)
    {
        let first = u64le(entry, 32);
        let last = u64le(entry, 40);
        if first > 0 && first <= last && last < length / sector {
            result.push((first * sector, (last + 1) * sector));
        }
    }
    Ok(result)
}
