use crate::disk::*;
use crate::extentref::{union, Blocks};
use std::rc::Rc;

pub const DEFAULT_BAND_SIZE: u64 = 64 * 1024 * 1024;

pub struct Bands {
    pub size: u64,
    pub candidates: u64,
    pub outside: u64,
    pub free_after: u64,
    pub newly_free: u64,
}

struct Space<'a> {
    bytes: &'a [u8],
    per_chunk: u64,
    per_cib: u64,
    per_cab: u64,
    chunks: u64,
    cibs: u64,
    cabs: u64,
    array_offset: usize,
    xid: Xid,
    pool: Blocks,
}

struct Chunk {
    start: u64,
    count: u64,
    free: u64,
    bitmap: PAddr,
}

impl<'a> Space<'a> {
    fn read(bytes: &'a [u8], blocks: u64) -> Result<Self> {
        let pool_base = u64le(bytes, 176);
        let pool_size = u64le(bytes, 152);
        require(
            pool_base <= blocks && pool_size <= blocks - pool_base,
            "space manager internal pool range",
        )?;
        let s = Self {
            bytes,
            per_chunk: u64::from(u32le(bytes, 36)),
            per_cib: u64::from(u32le(bytes, 40)),
            per_cab: u64::from(u32le(bytes, 44)),
            chunks: u64le(bytes, 56),
            cibs: u64::from(u32le(bytes, 64)),
            cabs: u64::from(u32le(bytes, 68)),
            array_offset: u32le(bytes, 80) as usize,
            xid: Xid(u64le(bytes, 16)),
            pool: pool_base..pool_base + pool_size,
        };
        require(
            u32le(bytes, 32) == BLOCK as u32
                && u64le(bytes, 48) == blocks
                && u64le(bytes, 88) == 0
                && (1..=BLOCK * 8).contains(&s.per_chunk)
                && (1..=(BLOCK - 40) / 32).contains(&s.per_cib)
                && (1..=(BLOCK - 40) / 8).contains(&s.per_cab)
                && s.chunks == blocks.div_ceil(s.per_chunk)
                && s.cibs == s.chunks.div_ceil(s.per_cib)
                && (s.cabs == 0 || s.cabs == s.cibs.div_ceil(s.per_cab)),
            "unsupported or invalid space manager geometry",
        )?;
        let addresses = if s.cabs == 0 { s.cibs } else { s.cabs };
        require(
            s.array_offset >= 0x150
                && s.array_offset <= bytes.len()
                && addresses <= ((bytes.len() - s.array_offset) / 8) as u64,
            "space manager address table outside checkpoint object",
        )?;
        Ok(s)
    }

    fn index(
        &self,
        disk: &mut Disk,
        address: PAddr,
        kind: u32,
        index: u64,
        count: u64,
    ) -> Result<Rc<[u8]>> {
        let data = disk.object(address, kind)?;
        require(
            u32le(&data, 24) == 0x40000000 | kind
                && u64le(&data, 8) == address.0
                && Xid(u64le(&data, 16)) <= self.xid
                && u64::from(u32le(&data, 32)) == index
                && u64::from(u32le(&data, 36)) == count,
            "space manager CAB/CIB identity or count",
        )?;
        Ok(data)
    }

    fn chunk(&self, disk: &mut Disk, number: u64) -> Result<Chunk> {
        require(number < self.chunks, "space manager chunk out of range")?;
        let cib_index = number / self.per_cib;
        let (table, address_offset) = if self.cabs == 0 {
            (None, self.array_offset + cib_index as usize * 8)
        } else {
            let cab_index = cib_index / self.per_cab;
            let cab_at = self.array_offset + cab_index as usize * 8;
            let count = self.per_cab.min(self.cibs - cab_index * self.per_cab);
            let cab = self.index(disk, PAddr(u64le(self.bytes, cab_at)), 6, cab_index, count)?;
            (Some(cab), 40 + (cib_index % self.per_cab) as usize * 8)
        };
        let address = PAddr(u64le(
            table.as_deref().unwrap_or(self.bytes),
            address_offset,
        ));
        let count = self.per_cib.min(self.chunks - cib_index * self.per_cib);
        let cib = self.index(disk, address, 7, cib_index, count)?;
        let at = 40 + (number % self.per_cib) as usize * 32;
        let chunk = Chunk {
            start: u64le(&cib, at + 8),
            count: u64::from(u32le(&cib, at + 16)),
            free: u64::from(u32le(&cib, at + 20)),
            bitmap: PAddr(u64le(&cib, at + 24)),
        };
        require(
            chunk.start == number * self.per_chunk
                && chunk.count == self.per_chunk.min(disk.blocks - chunk.start)
                && chunk.free <= chunk.count
                && Xid(u64le(&cib, at)) <= self.xid
                && (self.pool.contains(&chunk.bitmap.0)
                    || (chunk.bitmap.0 == 0 && chunk.free == chunk.count)),
            "invalid space manager chunk",
        )?;
        Ok(chunk)
    }
}

struct Bitmap {
    chunk: Chunk,
    raw: Option<Rc<[u8]>>,
}

impl Bitmap {
    fn read(disk: &mut Disk, space: &Space<'_>, block: u64) -> Result<Self> {
        let chunk = space.chunk(disk, block / space.per_chunk)?;
        // Chunk allocation bitmaps are headerless arrays, with no Fletcher field.
        let raw = (chunk.bitmap.0 != 0)
            .then(|| disk.raw(chunk.bitmap))
            .transpose()?;
        if let Some(raw) = &raw {
            let full_bytes = (chunk.count / 8) as usize;
            let tail_bits = (chunk.count % 8) as u32;
            let used: u64 = raw[..full_bytes]
                .iter()
                .map(|x| u64::from(x.count_ones()))
                .sum();
            let tail = raw.get(full_bytes).copied().unwrap_or_default()
                & (1u8 << tail_bits).wrapping_sub(1);
            require(
                used + u64::from(tail.count_ones()) == chunk.count - chunk.free,
                "space manager bitmap disagrees with chunk free count",
            )?;
        }
        Ok(Self { chunk, raw })
    }

    fn busy(&self, range: Blocks) -> bool {
        self.raw
            .as_ref()
            .is_some_and(|raw| self.any(range, |word| u64le(raw, word * 8)))
    }

    fn any_free(&self, range: Blocks) -> bool {
        self.raw
            .as_ref()
            .is_none_or(|raw| self.any(range, |word| !u64le(raw, word * 8)))
    }

    fn any(&self, range: Blocks, bits: impl Fn(usize) -> u64) -> bool {
        let start = range.start - self.chunk.start;
        let end = range.end - self.chunk.start;
        (start / 64..end.div_ceil(64)).any(|word| {
            let shift = start.saturating_sub(word * 64);
            let width = (end - word * 64).min(64);
            let mask = (u64::MAX << shift) & (u64::MAX >> (64 - width));
            bits(word as usize) & mask != 0
        })
    }
}

pub fn bands(
    disk: &mut Disk,
    bytes: &[u8],
    size: u64,
    origin: u64,
    released: &[Blocks],
) -> Result<Bands> {
    require(
        size > 0 && size.is_multiple_of(BLOCK),
        "band size must be a positive multiple of 4096 bytes",
    )?;
    let space = Space::read(bytes, disk.blocks)?;
    let offset = disk.offset + origin;
    let container_end = offset + disk.blocks * BLOCK;
    let candidates = union(
        released
            .iter()
            .map(|range| {
                (offset + range.start * BLOCK) / size..(offset + range.end * BLOCK).div_ceil(size)
            })
            .collect(),
    );
    let mut report = Bands {
        size,
        candidates: 0,
        outside: 0,
        free_after: 0,
        newly_free: 0,
    };
    let mut bitmap: Option<Bitmap> = None;
    for band in candidates.into_iter().flatten() {
        let start = band * size;
        let Some(end) = start.checked_add(size) else {
            continue;
        };
        if start < offset || end > container_end {
            report.outside += 1;
            continue;
        }
        report.candidates += 1;
        let range = (start - offset) / BLOCK..(end - offset).div_ceil(BLOCK);
        let (allocated, remains) = band_state(disk, &space, &mut bitmap, range, released)?;
        if !remains {
            report.free_after += 1;
            report.newly_free += u64::from(allocated);
        }
    }
    Ok(report)
}

fn band_state(
    disk: &mut Disk,
    space: &Space<'_>,
    current: &mut Option<Bitmap>,
    range: Blocks,
    released: &[Blocks],
) -> Result<(bool, bool)> {
    let mut position = range.start;
    let mut allocated = false;
    let mut index = released.partition_point(|r| r.end <= position);
    while position < range.end {
        if current.as_ref().is_none_or(|map| {
            position < map.chunk.start || position >= map.chunk.start + map.chunk.count
        }) {
            *current = Some(Bitmap::read(disk, space, position)?);
        }
        let map = current.as_ref().unwrap();
        let chunk_end = range.end.min(map.chunk.start + map.chunk.count);
        while position < chunk_end {
            let (end, releasing) = match released.get(index) {
                Some(r) if position >= r.start => (chunk_end.min(r.end), true),
                Some(r) => (chunk_end.min(r.start), false),
                None => (chunk_end, false),
            };
            if map.busy(position..end) {
                if !releasing {
                    return Ok((true, true));
                }
                allocated = true;
            }
            require(
                !releasing || !map.any_free(position..end),
                "referenced file block is free in the space manager bitmap",
            )?;
            position = end;
            if released.get(index).is_some_and(|r| r.end == position) {
                index += 1;
            }
        }
    }
    Ok((allocated, false))
}
