use crate::disk::*;
use crate::extentref::{union, Blocks};
use crate::fs::View;
use crate::tree::*;
use crate::writer::target::ViewTarget;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// One physical extentref B-tree record (`j_phys_ext_key_t` -> `j_phys_ext_val_t`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExtRecord {
    pub start: u64,
    pub end: u64,
    pub count: i64,
    pub is_new: bool,
    pub owner: u64,
}

impl ExtRecord {
    pub fn encode_key(&self) -> Vec<u8> {
        record_key(self.start, 2).to_vec()
    }

    pub fn encode_val(&self) -> Vec<u8> {
        let length = self.end - self.start;
        let kind: u64 = if self.is_new { 1 } else { 2 };
        let len_and_kind = (kind << 60) | (length & ID_MASK);
        let mut val = vec![0u8; 20];
        put_u64le(&mut val, 0, len_and_kind);
        put_u64le(&mut val, 8, self.owner);
        put_u32le(&mut val, 16, (self.count as i32) as u32);
        val
    }
}

/// Surgical B-tree edits for one view's extentref tree.
#[derive(Clone, Debug, Default)]
pub struct ViewExtentEdits {
    /// Existing extentref keys to delete (or overwrite).
    pub delete_keys: Vec<Vec<u8>>,
    /// New/replacement extentref `(key, val)` records to insert.
    pub put_records: Vec<(Vec<u8>, Vec<u8>)>,
    /// Non-target clone sharing refusals discovered in this view.
    pub refusals: Vec<String>,
}

impl ViewExtentEdits {
    pub fn is_empty(&self) -> bool {
        self.delete_keys.is_empty() && self.put_records.is_empty()
    }
}

/// Complete extentref rebase plan across all views (snapshots + live).
#[derive(Clone, Debug)]
pub struct ExtentRebasePlan {
    pub per_view: Vec<ViewExtentEdits>,
    /// Physical data block ranges whose final reference across all views dropped to 0.
    pub freed_data: Vec<Blocks>,
    /// Physical data block ranges freed from snapshots but still held by live.
    pub held_by_live: Vec<Blocks>,
}

fn target_ranges(target: &ViewTarget) -> Vec<Blocks> {
    target
        .extents
        .iter()
        .filter(|e| e.paddr.0 != 0)
        .map(|e| e.paddr.0..e.paddr.0 + e.length.div_ceil(BLOCK))
        .collect()
}

fn coverage_events(ranges: &[Blocks]) -> BTreeMap<u64, i64> {
    let mut events = BTreeMap::new();
    for r in ranges {
        *events.entry(r.start).or_default() += 1;
        *events.entry(r.end).or_default() -= 1;
    }
    events
}

fn decode_ext_record(key: &[u8], val: &[u8], blocks: u64) -> Result<ExtRecord> {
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
    let count = i64::from(u32le(val, 16) as i32);
    let owner = u64le(val, 8);
    let is_new = match raw >> 60 {
        1 if count > 0 && owner > 0 && owner <= ID_MASK => true,
        2 if owner == u64::MAX => false,
        k => {
            return Err(format!(
                "unsupported extentref kind {k}, owner {owner:#x}, count {count} at {start}"
            ))
        }
    };
    Ok(ExtRecord {
        start,
        end,
        count,
        is_new,
        owner,
    })
}

fn walk_extentref_spans(
    disk: &mut Disk,
    tree: Tree,
    oid: Oid,
    expected_level: Option<u16>,
    spans: &[Blocks],
    result: &mut BTreeMap<u64, ExtRecord>,
    leaf_intervals: &mut Vec<(u64, u64)>,
) -> Result<()> {
    if spans.is_empty() {
        return Ok(());
    }
    let node = tree.node(disk, oid, expected_level)?;
    if node.count == 0 {
        return Ok(());
    }
    if node.level == 0 {
        let blocks = disk.blocks;
        let first_start = prefix(node.entry(0)?.0).0;
        let last_start = prefix(node.entry(node.count - 1)?.0).0;
        leaf_intervals.push((first_start, last_start));
        let max_end = spans[spans.len() - 1].end;
        let mut si = 0usize;
        for i in 0..node.count {
            let (key, val) = node.entry(i)?;
            let (start, kind) = prefix(key);
            require(
                kind == 2 && key.len() == 8 && val.len() == 20,
                "invalid physical extent record",
            )?;
            if start >= max_end {
                break;
            }
            while si < spans.len() && spans[si].end <= start {
                si += 1;
            }
            if si == spans.len() {
                break;
            }
            let length = u64le(val, 0) & ID_MASK;
            let end = start.saturating_add(length);
            if end > spans[si].start {
                let rec = decode_ext_record(key, val, blocks)?;
                require(
                    result.insert(rec.start, rec).is_none_or(|old| old == rec),
                    "conflicting physical extent records at one address",
                )?;
            }
        }
        return Ok(());
    }
    let mut children = Vec::with_capacity(node.count);
    for c in 0..node.count {
        let (key, val) = node.entry(c)?;
        let (start, kind) = prefix(key);
        require(
            kind == 2 && key.len() == 8 && val.len() == 8,
            "invalid extentref internal entry",
        )?;
        children.push((start, Oid(u64le(val, 0))));
    }
    let child_level = Some(node.level - 1);
    for c in 0..children.len() {
        let low_bound = children[c].0;
        let high_bound = if c + 1 < children.len() {
            children[c + 1].0
        } else {
            u64::MAX
        };
        let lo = spans.partition_point(|s| s.end <= low_bound);
        let hi = if high_bound == u64::MAX {
            spans.len()
        } else {
            spans.partition_point(|s| s.start <= high_bound)
        };
        if lo < hi {
            walk_extentref_spans(
                disk,
                tree,
                children[c].1,
                child_level,
                &spans[lo..hi],
                result,
                leaf_intervals,
            )?;
        }
    }
    Ok(())
}

fn read_overlapping_records_into(
    disk: &mut Disk,
    extentref_root: PAddr,
    newest: Xid,
    spans: &[Blocks],
    result: &mut BTreeMap<u64, ExtRecord>,
) -> Result<()> {
    if extentref_root.0 == 0 || spans.is_empty() {
        return Ok(());
    }
    let tree = Tree {
        root: Oid(extentref_root.0),
        xid: newest,
        omap: None,
        spec: Spec {
            subtype: 15,
            storage: 0x40000000,
            fixed: None,
        },
    };
    let blocks = disk.blocks;
    let mut leaf_intervals = Vec::new();
    walk_extentref_spans(
        disk,
        tree,
        tree.root,
        None,
        spans,
        result,
        &mut leaf_intervals,
    )?;

    // For any span whose `start` was not inside `[first, last]` of any visited leaf,
    // check its single predecessor record via `floor_key` so boundary-crossing extents
    // living at the tail of an unvisited preceding leaf are never missed.
    let mut li = 0usize;
    let mut checked_floor_keys: BTreeSet<Vec<u8>> = BTreeSet::new();
    for span in spans {
        while li < leaf_intervals.len() && leaf_intervals[li].1 < span.start {
            li += 1;
        }
        let covered = li < leaf_intervals.len()
            && leaf_intervals[li].0 <= span.start
            && span.start <= leaf_intervals[li].1;
        if covered {
            continue;
        }
        let low = record_key(span.start, 2);
        if let Some(fk) = tree.floor_key(disk, &low, by_prefix)? {
            if checked_floor_keys.insert(fk.clone()) {
                tree.walk(disk, Some(KeyRange::one(&fk, by_prefix)), |_, (key, val)| {
                    let rec = decode_ext_record(key, val, blocks)?;
                    if rec.end > span.start {
                        require(
                            result.insert(rec.start, rec).is_none_or(|old| old == rec),
                            "conflicting physical extent records at one address",
                        )?;
                    }
                    Ok(())
                })?;
            }
        }
    }

    let mut prev_end = 0;
    for rec in result.values() {
        require(rec.start >= prev_end, "overlapping physical extent records")?;
        prev_end = rec.end;
    }
    Ok(())
}

fn diff_spans(next: &[Blocks], prev: &[Blocks]) -> Vec<Blocks> {
    let mut out = Vec::new();
    let mut pi = 0usize;
    for n in next {
        let mut cur = n.start;
        while pi < prev.len() && prev[pi].end <= cur {
            pi += 1;
        }
        let mut pj = pi;
        while pj < prev.len() && prev[pj].start < n.end {
            if prev[pj].start > cur {
                out.push(cur..prev[pj].start);
            }
            cur = cur.max(prev[pj].end);
            if cur >= n.end {
                break;
            }
            pj += 1;
        }
        if cur < n.end {
            out.push(cur..n.end);
        }
    }
    out
}

/// Compute exact surgical delta extentref mutations across all views (snapshots + live)
/// for removing `targets[v]` in each view `v`.
///
/// Only reads and rewrites extentref records overlapping the union of target physical ranges
/// (expanded to closed overlap with existing records so split boundaries stay exact).
pub fn plan_extentref_rebase(
    disk: &mut Disk,
    views: &[View],
    targets: &[ViewTarget],
) -> Result<ExtentRebasePlan> {
    require(views.len() == targets.len(), "views/targets length mismatch")?;
    let nviews = views.len();
    let per_view_ranges: Vec<Vec<Blocks>> = targets.iter().map(target_ranges).collect();
    let initial_targets = union(per_view_ranges.iter().flatten().cloned().collect());
    if initial_targets.is_empty() {
        return Ok(ExtentRebasePlan {
            per_view: vec![ViewExtentEdits::default(); nviews],
            freed_data: Vec::new(),
            held_by_live: Vec::new(),
        });
    }

    let newest = views
        .iter()
        .map(|v| v.volume.xid)
        .max()
        .unwrap_or(Xid(0));

    // Step 1: Close overlap spans across all views.
    // If view A has a wide record [100..200) overlapping target [120..150), we must also
    // read view B's records over [100..200) so re-encoding the untouched [100..120) and [150..200)
    // halves knows view B's state across the full split record!
    let mut query_spans = initial_targets.clone();
    let mut pending_spans = initial_targets.clone();
    let mut by_root: HashMap<u64, BTreeMap<u64, ExtRecord>> = HashMap::new();
    loop {
        let mut queried_roots: BTreeSet<u64> = BTreeSet::new();
        for view in views {
            let root = view.extentref.0;
            if root == 0 || !queried_roots.insert(root) {
                continue;
            }
            let map = by_root.entry(root).or_default();
            read_overlapping_records_into(disk, view.extentref, newest, &pending_spans, map)
                .map_err(|e| {
                    format!(
                        "extentrefs for view {} (xid {}): {e}",
                        view.name, view.volume.xid.0
                    )
                })?;
        }

        let mut expanded = query_spans.clone();
        for recs in by_root.values() {
            for r in recs.values() {
                expanded.push(r.start..r.end);
            }
        }
        let next_spans = union(expanded);
        if next_spans == query_spans {
            break;
        }
        pending_spans = diff_spans(&next_spans, &query_spans);
        query_spans = next_spans;
    }
    let inventory: Vec<Vec<ExtRecord>> = views
        .iter()
        .map(|view| {
            by_root
                .get(&view.extentref.0)
                .map(|m| m.values().copied().collect())
                .unwrap_or_default()
        })
        .collect();

    // Step 2: Partition `query_spans` into elementary segments at every record and target boundary.
    let mut boundaries = BTreeSet::new();
    for s in &query_spans {
        boundaries.insert(s.start);
        boundaries.insert(s.end);
    }
    for r in per_view_ranges.iter().flatten() {
        boundaries.insert(r.start);
        boundaries.insert(r.end);
    }
    for r in inventory.iter().flatten() {
        boundaries.insert(r.start);
        boundaries.insert(r.end);
    }

    let mut segs: Vec<Blocks> = Vec::new();
    let mut biter = boundaries.iter().copied().peekable();
    let mut sp_idx = 0;
    while let Some(start) = biter.next() {
        let Some(&end) = biter.peek() else { break };
        while sp_idx < query_spans.len() && query_spans[sp_idx].end <= start {
            sp_idx += 1;
        }
        if sp_idx < query_spans.len() && query_spans[sp_idx].start <= start {
            segs.push(start..end);
        }
    }

    // Step 3: Sweep across views to compute exact before/after (refs, owner) on each segment,
    // verify non-target sharing, and collect new per-view delta records.
    struct SegState {
        range: Blocks,
        before_refs: i64,
        before_owner: u64,
        after_refs: i64,
        after_owner: u64,
        had_any_before: bool,
        has_any_after: bool,
        removed_in_snap: bool,
        held_in_other_snap: bool,
    }

    let mut states: Vec<SegState> = segs
        .into_iter()
        .map(|range| SegState {
            range,
            before_refs: 0,
            before_owner: 0,
            after_refs: 0,
            after_owner: 0,
            had_any_before: false,
            has_any_after: false,
            removed_in_snap: false,
            held_in_other_snap: false,
        })
        .collect();

    let mut per_view_new: Vec<Vec<ExtRecord>> = vec![Vec::new(); nviews];
    let mut per_view_refusals: Vec<Vec<String>> = vec![Vec::new(); nviews];

    for v in 0..nviews {
        let view = &views[v];
        let events = coverage_events(&per_view_ranges[v]);
        let mut ev_iter = events.into_iter().peekable();
        let mut rem_count: i64 = 0;
        let mut rec_iter = inventory[v].iter().peekable();

        for st in &mut states {
            let start = st.range.start;
            let end = st.range.end;
            while ev_iter.peek().is_some_and(|(at, _)| *at <= start) {
                rem_count += ev_iter.next().unwrap().1;
            }
            while rec_iter.peek().is_some_and(|r| r.end <= start) {
                rec_iter.next();
            }

            // Apply existing extentref change to `before` state.
            if let Some(ch) = rec_iter.peek().filter(|r| r.start <= start) {
                if ch.is_new {
                    require(
                        st.before_refs == 0,
                        &format!(
                            "NEW extentref overlaps retained references at {}..{} in view {}",
                            start, end, view.name
                        ),
                    )?;
                    st.before_refs = ch.count;
                    st.before_owner = ch.owner;
                } else {
                    let next = st.before_refs + ch.count;
                    if st.before_owner == 0 || !(0..=i64::from(i32::MAX)).contains(&next) {
                        return Err(format!(
                            "invalid extentref UPDATE at {}..{} in view {}: {} + {} = {next}",
                            start, end, view.name, st.before_refs, ch.count
                        ));
                    }
                    st.before_refs = next;
                }
            }

            if st.before_refs < rem_count {
                return Err(format!(
                    "extentref count {} below removed references {} at {}..{} in view {}",
                    st.before_refs, rem_count, start, end, view.name
                ));
            }
            if rem_count > 0 && st.before_refs > rem_count {
                per_view_refusals[v].push(format!(
                    "view {} (xid {}): blocks {}..{} shared with non-target file (refs={}, target_refs={})",
                    view.name, view.volume.xid.0, start, end, st.before_refs, rem_count
                ));
            }

            let target_after_refs = st.before_refs - rem_count;
            let target_after_owner = if target_after_refs > 0 {
                st.before_owner
            } else {
                0
            };

            if st.before_refs > 0 {
                st.had_any_before = true;
            }
            if target_after_refs > 0 {
                st.has_any_after = true;
            }
            if !view.live {
                if rem_count > 0 {
                    st.removed_in_snap = true;
                }
                if target_after_refs > 0 {
                    st.held_in_other_snap = true;
                }
            }

            // Emit delta record for view `v` transitioning from (st.after_refs, st.after_owner)
            // to (target_after_refs, target_after_owner).
            let emitted: Option<ExtRecord> = match (st.after_refs, target_after_refs) {
                (0, 0) => None,
                (0, cur) => Some(ExtRecord {
                    start,
                    end,
                    count: cur,
                    is_new: true,
                    owner: target_after_owner,
                }),
                (prev, cur) if prev == cur => {
                    require(
                        st.after_owner == target_after_owner,
                        &format!(
                            "extentref owner changed without zeroing at {}..{} in view {}",
                            start, end, view.name
                        ),
                    )?;
                    None
                }
                (prev, cur) => {
                    if cur > 0 {
                        require(
                            st.after_owner == target_after_owner,
                            &format!(
                                "extentref owner changed during update at {}..{} in view {}",
                                start, end, view.name
                            ),
                        )?;
                    }
                    Some(ExtRecord {
                        start,
                        end,
                        count: cur - prev,
                        is_new: false,
                        owner: u64::MAX,
                    })
                }
            };

            if let Some(rec) = emitted {
                // Coalesce with preceding record in this view if contiguous and identical metadata.
                if let Some(last) = per_view_new[v].last_mut() {
                    if last.end == rec.start
                        && last.is_new == rec.is_new
                        && last.owner == rec.owner
                        && last.count == rec.count
                    {
                        last.end = rec.end;
                    } else {
                        per_view_new[v].push(rec);
                    }
                } else {
                    per_view_new[v].push(rec);
                }
            }

            st.after_refs = target_after_refs;
            if target_after_refs > 0 {
                st.after_owner = target_after_owner;
            } else {
                st.after_owner = 0;
            }
        }
    }

    // Step 4: Diff `inventory[v]` vs `per_view_new[v]` to produce minimal B-tree edits.
    let mut per_view = Vec::with_capacity(nviews);
    for v in 0..nviews {
        let mut edits = ViewExtentEdits {
            refusals: std::mem::take(&mut per_view_refusals[v]),
            ..Default::default()
        };
        if inventory[v] != per_view_new[v] {
            let old_map: BTreeMap<u64, ExtRecord> =
                inventory[v].iter().map(|r| (r.start, *r)).collect();
            let new_map: BTreeMap<u64, ExtRecord> =
                per_view_new[v].iter().map(|r| (r.start, *r)).collect();
            for (&start, old_rec) in &old_map {
                if !new_map.contains_key(&start) {
                    edits.delete_keys.push(old_rec.encode_key());
                }
            }
            for (&start, new_rec) in &new_map {
                if old_map.get(&start) != Some(new_rec) {
                    edits
                        .put_records
                        .push((new_rec.encode_key(), new_rec.encode_val()));
                }
            }
        }
        per_view.push(edits);
    }

    // Step 5: Compute freed and held-by-live ranges.
    let mut freed_raw = Vec::new();
    let mut held_raw = Vec::new();
    for st in &states {
        if st.had_any_before && !st.has_any_after {
            freed_raw.push(st.range.clone());
        } else if st.removed_in_snap && !st.held_in_other_snap && st.has_any_after {
            held_raw.push(st.range.clone());
        }
    }

    Ok(ExtentRebasePlan {
        per_view,
        freed_data: union(freed_raw),
        held_by_live: union(held_raw),
    })
}
