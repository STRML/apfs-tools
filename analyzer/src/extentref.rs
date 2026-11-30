use crate::disk::*;
use crate::fs::{FileVersion, View};
use crate::tree::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

pub type Blocks = Range<u64>;

pub struct References {
    pub views: Vec<ViewReferences>,
    pub freed: Vec<Blocks>,
    pub live_held: Vec<Blocks>,
    pub live_only: Vec<Blocks>,
}

#[derive(Default)]
pub struct ViewReferences {
    pub record_count: u64,
    pub by_refcount: BTreeMap<i64, u64>,
    pub shared: Vec<Blocks>,
}

#[derive(Clone, Copy, PartialEq)]
struct Change {
    start: u64,
    end: u64,
    count: i64,
    new: bool,
    owner: u64,
}

pub fn union(mut ranges: Vec<Blocks>) -> Vec<Blocks> {
    ranges.sort_unstable_by_key(|r| r.start);
    let mut result = Vec::new();
    for range in ranges {
        append(&mut result, range);
    }
    result
}

fn append(ranges: &mut Vec<Blocks>, range: Blocks) {
    if let Some(last) = ranges.last_mut().filter(|last| last.end >= range.start) {
        last.end = last.end.max(range.end);
    } else {
        ranges.push(range);
    }
}

pub fn block_count(ranges: &[Blocks]) -> u64 {
    ranges.iter().map(|range| range.end - range.start).sum()
}

fn file_ranges(file: Option<&FileVersion>) -> Vec<Blocks> {
    file.into_iter()
        .flat_map(|f| &f.extents)
        .filter(|e| e.paddr.0 != 0)
        .map(|e| e.paddr.0..e.paddr.0 + e.length.div_ceil(BLOCK))
        .collect()
}

fn changes(
    disk: &mut Disk,
    view: &View,
    newest: Xid,
    targets: &[Blocks],
) -> Result<(u64, Vec<Change>)> {
    if view.extentref.0 == 0 {
        return Ok((0, Vec::new()));
    }
    let tree = Tree {
        root: Oid(view.extentref.0),
        xid: newest,
        omap: None,
        spec: Spec {
            subtype: 15,
            storage: 0x40000000,
            fixed: None,
        },
    };
    let count = tree.root(disk)?.total.unwrap();
    let mut result = BTreeMap::new();
    let blocks = disk.blocks;
    for target in targets {
        let low = record_key(target.start, 2);
        let high = record_key(target.end - 1, 2);
        let first = tree.floor_key(disk, &low, by_prefix)?;
        let range = KeyRange {
            low: first.as_deref().unwrap_or(&low),
            high: &high,
            compare: by_prefix,
        };
        tree.walk(disk, Some(range), |_, (key, val)| {
            let (start, kind) = prefix(key);
            require(
                kind == 2 && key.len() == 8 && val.len() == 20,
                "invalid physical extent record",
            )?;
            let raw = u64le(val, 0);
            let length = raw & ID_MASK;
            require(
                length > 0 && start < blocks && length <= blocks - start,
                "invalid physical extent range",
            )?;
            let end = start + length;
            if end <= target.start {
                return Ok(());
            }
            let count = i64::from(u32le(val, 16) as i32);
            let owner = u64le(val, 8);
            let new = match raw >> 60 {
                1 if count > 0 && owner > 0 && owner <= ID_MASK => true,
                2 if owner == u64::MAX => false,
                kind => {
                    return Err(format!(
                    "unsupported extentref kind {kind}, owner {owner:#x}, count {count} at {start}"
                ))
                }
            };
            let change = Change {
                start,
                end,
                count,
                new,
                owner,
            };
            require(
                result.insert(start, change).is_none_or(|old| old == change),
                "conflicting physical extent records at one address",
            )
        })?;
    }
    let mut end = 0;
    for change in result.values() {
        require(change.start >= end, "overlapping physical extent records")?;
        end = change.end;
    }
    Ok((count, result.into_values().collect()))
}

fn coverage(ranges: &[Blocks]) -> BTreeMap<u64, i64> {
    let mut events = BTreeMap::new();
    for range in ranges {
        *events.entry(range.start).or_default() += 1;
        *events.entry(range.end).or_default() -= 1;
    }
    events
}

struct Segment {
    range: Blocks,
    references: i64,
    owner: u64,
    snapshot_target: bool,
    snapshot_other: bool,
}

pub fn analyze(
    disk: &mut Disk,
    views: &[View],
    files: &[Option<FileVersion>],
) -> Result<References> {
    let ranges: Vec<_> = files
        .iter()
        .map(|file| file_ranges(file.as_ref()))
        .collect();
    let targets = union(ranges.iter().flatten().cloned().collect());
    let newest = views
        .iter()
        .map(|view| view.volume.xid)
        .max()
        .unwrap_or(Xid(0));
    let inventory = views
        .iter()
        .map(|view| {
            changes(disk, view, newest, &targets).map_err(|err| {
                format!(
                    "extentrefs for view {} (xid {}): {err}",
                    view.name, view.volume.xid.0
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let mut boundaries = BTreeSet::new();
    for range in ranges.iter().flatten() {
        boundaries.extend([range.start, range.end]);
    }
    for change in inventory.iter().flat_map(|(_, records)| records) {
        boundaries.extend([change.start, change.end]);
    }
    let mut segments = Vec::new();
    let mut position = boundaries.iter().copied().peekable();
    let mut target = 0;
    while let Some(start) = position.next() {
        let Some(&end) = position.peek() else {
            break;
        };
        while target < targets.len() && targets[target].end <= start {
            target += 1;
        }
        if target < targets.len() && targets[target].start <= start {
            segments.push(Segment {
                range: start..end,
                references: 0,
                owner: 0,
                snapshot_target: false,
                snapshot_other: false,
            });
        }
    }
    let mut report = References {
        views: Vec::new(),
        freed: Vec::new(),
        live_held: Vec::new(),
        live_only: Vec::new(),
    };
    for ((view, ranges), (record_count, records)) in views.iter().zip(ranges).zip(inventory) {
        let events = coverage(&ranges);
        let mut events = events.into_iter().peekable();
        let mut file_count = 0;
        let mut records = records.iter().peekable();
        let mut row = ViewReferences {
            record_count,
            ..Default::default()
        };
        for segment in &mut segments {
            let start = segment.range.start;
            while events.peek().is_some_and(|(at, _)| *at <= start) {
                file_count += events.next().unwrap().1;
            }
            while records.peek().is_some_and(|r| r.end <= start) {
                records.next();
            }
            if let Some(change) = records.peek().filter(|r| r.start <= start) {
                apply(segment, change, view)?;
            }
            if segment.references < file_count {
                return Err(format!("extentref count {} below file references {file_count} at blocks {}..{} in view {}",
                    segment.references, start, segment.range.end, view.name));
            }
            if file_count > 0 {
                let length = segment.range.end - start;
                *row.by_refcount.entry(segment.references).or_default() += length;
                if segment.references > 1 {
                    append(&mut row.shared, segment.range.clone());
                }
            }
            if view.live {
                if segment.snapshot_target && !segment.snapshot_other {
                    if segment.references == 0 {
                        append(&mut report.freed, segment.range.clone());
                    } else {
                        append(&mut report.live_held, segment.range.clone());
                    }
                } else if file_count > 0
                    && !segment.snapshot_other
                    && segment.references == file_count
                {
                    append(&mut report.live_only, segment.range.clone());
                }
            } else {
                segment.snapshot_target |= file_count > 0;
                segment.snapshot_other |= segment.references > file_count;
            }
        }
        report.views.push(row);
    }
    Ok(report)
}

fn apply(segment: &mut Segment, change: &Change, view: &View) -> Result<()> {
    if change.new {
        require(
            segment.references == 0,
            "NEW extentref overlaps retained references",
        )?;
        segment.references = change.count;
        segment.owner = change.owner;
    } else {
        let after = segment.references + change.count;
        if segment.owner == 0 || !(0..=i64::from(i32::MAX)).contains(&after) {
            return Err(format!(
                "invalid extentref UPDATE for blocks {}..{} in view {}: {} + {} = {after}",
                segment.range.start, segment.range.end, view.name, segment.references, change.count
            ));
        }
        segment.references = after;
    }
    Ok(())
}
