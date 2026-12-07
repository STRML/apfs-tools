use crate::disk::*;
use crate::extentref::{union, Blocks};
use crate::fs::View;
use crate::tree::*;
use crate::writer::target::ViewTarget;
use std::collections::{BTreeMap, BTreeSet};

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

fn read_overlapping_records(
    disk: &mut Disk,
    view: &View,
    newest: Xid,
    spans: &[Blocks],
) -> Result<Vec<ExtRecord>> {
    if view.extentref.0 == 0 || spans.is_empty() {
        return Ok(Vec::new());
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
    let blocks = disk.blocks;
    let mut result = BTreeMap::new();
    for span in spans {
        let low = record_key(span.start, 2);
        let high = record_key(span.end - 1, 2);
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
            if end <= span.start {
                return Ok(());
            }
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
            let rec = ExtRecord {
                start,
                end,
                count,
                is_new,
                owner,
            };
            require(
                result.insert(start, rec).is_none_or(|old| old == rec),
                "conflicting physical extent records at one address",
            )
        })?;
    }
    let mut prev_end = 0;
    for rec in result.values() {
        require(rec.start >= prev_end, "overlapping physical extent records")?;
        prev_end = rec.end;
    }
    Ok(result.into_values().collect())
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
    let mut inventory: Vec<Vec<ExtRecord>>;
    loop {
        inventory = views
            .iter()
            .map(|view| {
                read_overlapping_records(disk, view, newest, &query_spans).map_err(|e| {
                    format!(
                        "extentrefs for view {} (xid {}): {e}",
                        view.name, view.volume.xid.0
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        let mut expanded = query_spans.clone();
        for recs in &inventory {
            for r in recs {
                expanded.push(r.start..r.end);
            }
        }
        let next_spans = union(expanded);
        if next_spans == query_spans {
            break;
        }
        query_spans = next_spans;
    }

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
