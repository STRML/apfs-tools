use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, Metadata, OpenOptions};
use std::os::unix::fs::FileExt;
use std::os::unix::fs::FileTypeExt;
use std::rc::Rc;

pub type Result<T> = std::result::Result<T, String>;
pub const BLOCK: u64 = 4096;
pub const ID_MASK: u64 = (1 << 60) - 1;
const CACHE_CAPACITY: usize = 65_536;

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
pub fn put_u16le(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u32le(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes());
}
pub fn put_u64le(b: &mut [u8], i: usize, v: u64) {
    b[i..i + 8].copy_from_slice(&v.to_le_bytes());
}

/// Write obj_phys_t header fields and Fletcher-64 checksum over the whole buffer.
pub fn seal_object(b: &mut [u8], oid: u64, xid: u64, o_type: u32, o_subtype: u32) {
    debug_assert!(b.len() >= BLOCK as usize && b.len() % BLOCK as usize == 0);
    put_u64le(b, 8, oid);
    put_u64le(b, 16, xid);
    put_u32le(b, 24, o_type);
    put_u32le(b, 28, o_subtype);
    let cksum = fletcher(b);
    put_u64le(b, 0, cksum);
}

/// Pure-Rust SHA-256 (FIPS 180-4) for deterministic plan digests and undo journal integrity.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn sha256_hex(data: &[u8]) -> String {
    use std::fmt::Write;
    let digest = sha256(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        write!(s, "{b:02x}").unwrap();
    }
    s
}

pub fn require(ok: bool, reason: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(reason.into())
    }
}

/// Flush file or raw disk contents to durable storage.
///
/// On Apple platforms, both `File::sync_all` and `File::sync_data` use
/// `fcntl(F_FULLFSYNC)`, which returns `ENOTTY` (25), `ENOTSUP` (45),
/// `EOPNOTSUPP` (102), or `EINVAL` (22) on raw `/dev/rdisk*` character devices
/// (whose writes are already unbuffered) as well as VirtioFS and SMB mounts.
/// Tolerate only those unsupported-ioctl errors so real I/O failures still fail.
pub fn sync_file(file: &File) -> std::io::Result<()> {
    match file.sync_all() {
        Ok(()) => Ok(()),
        #[cfg(target_vendor = "apple")]
        Err(e) if matches!(e.raw_os_error(), Some(22 | 25 | 45 | 102)) => match file.sync_data() {
            Ok(()) => Ok(()),
            Err(e2) if matches!(e2.raw_os_error(), Some(22 | 25 | 45 | 102)) => Ok(()),
            Err(e2) => Err(e2),
        },
        Err(e) => Err(e),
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
        Self::open_mode(path, false)
    }

    pub fn open_rw(path: &str) -> Result<(Self, Vec<u8>)> {
        Self::open_mode(path, true)
    }

    fn open_mode(path: &str, write: bool) -> Result<(Self, Vec<u8>)> {
        let meta = std::fs::metadata(path).map_err(|e| format!("stat image: {e}"))?;
        require(
            readable(&meta),
            "image must be a regular file or a raw disk device",
        )?;
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .open(path)
            .map_err(|e| format!("open image: {e}"))?;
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

    pub fn write_block(&mut self, address: PAddr, data: &[u8]) -> Result<()> {
        require(
            data.len() == BLOCK as usize && address.0 < self.blocks,
            "write_block length or address out of bounds",
        )?;
        self.file
            .write_all_at(data, self.offset + address.0 * BLOCK)
            .map_err(|e| format!("write block {:#x}: {e}", address.0))?;
        let key = BlockNum(address.0);
        self.cache.remove(&key);
        self.verified.remove(&key);
        Ok(())
    }

    pub fn write_span(&mut self, address: PAddr, data: &[u8]) -> Result<()> {
        require(
            !data.is_empty() && data.len() % BLOCK as usize == 0,
            "write_span must be a non-empty multiple of 4096 bytes",
        )?;
        let count = (data.len() / BLOCK as usize) as u64;
        require(
            address.0 < self.blocks && count <= self.blocks - address.0,
            "write_span range outside container",
        )?;
        self.file
            .write_all_at(data, self.offset + address.0 * BLOCK)
            .map_err(|e| format!("write span {:#x} ({count} blocks): {e}", address.0))?;
        for b in address.0..address.0 + count {
            let key = BlockNum(b);
            self.cache.remove(&key);
            self.verified.remove(&key);
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        sync_file(&self.file).map_err(|e| format!("flush image: {e}"))
    }

    pub fn raw(&mut self, address: PAddr) -> Result<Rc<[u8]>> {
        let key = BlockNum(address.0);
        if let Some(data) = self.cache.get(&key) {
            return Ok(data.clone());
        }
        let data: Rc<[u8]> = self.span(address, 1)?.into();
        if self.cache.len() >= CACHE_CAPACITY {
            while let Some(evicted) = self.lru.pop_front() {
                if self.cache.remove(&evicted).is_some() {
                    self.verified.remove(&evicted);
                    break;
                }
            }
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
