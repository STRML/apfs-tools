use crate::disk::*;
use crate::extentref::{Blocks, References};
use crate::fs::{FileVersion, View};
use crate::tree::*;
use std::collections::{BTreeMap, BTreeSet};

pub struct Plan {
    pub views: Vec<ViewPlan>,
    pub markers: Vec<Marker>,
    pub refusals: Vec<String>,
}

pub struct ViewPlan {
    pub nodes: BTreeSet<PAddr>,
    pub removed: BTreeSet<PAddr>,
    pub closure_nodes: BTreeSet<PAddr>,
    pub initial: bool,
    pub new_nodes: usize,
}

impl ViewPlan {
    pub fn added(&self) -> bool {
        !self.initial && !self.nodes.is_empty()
    }
}

pub struct Marker {
    pub oid: Oid,
    pub xid: Xid,
    pub neighbor_xid: Xid,
    pub action: &'static str,
}

pub fn analyze(
    disk: &mut Disk,
    views: &[View],
    files: &[Option<FileVersion>],
    refs: &References,
) -> Result<Plan> {
    let mut plan = Plan {
        views: Vec::new(),
        markers: Vec::new(),
        refusals: Vec::new(),
    };
    for ((view, file), references) in views.iter().zip(files).zip(&refs.views) {
        let mut row = ViewPlan {
            nodes: BTreeSet::new(),
            removed: BTreeSet::new(),
            closure_nodes: BTreeSet::new(),
            initial: false,
            new_nodes: 0,
        };
        if let Some(file) = file {
            for reason in &file.refusals {
                plan.refusals.push(format!(
                    "{} (xid {}, inode {}): {reason}",
                    view.name, view.volume.xid.0, file.inode
                ));
            }
            if let Some(Blocks { start, end }) = references.shared.first() {
                plan.refusals.push(format!(
                    "{} (xid {}, inode {}): clone-shared physical blocks {start}..{end}",
                    view.name, view.volume.xid.0, file.inode
                ));
            }
            if !view.live {
                row.nodes.clone_from(&file.nodes);
                row.initial = true;
                project_edits(disk, view, file, &mut row)?;
            }
        }
        plan.views.push(row);
    }
    let mut pending: BTreeSet<_> = plan
        .views
        .iter()
        .flat_map(|r| r.nodes.iter().copied())
        .collect();
    let mut done = BTreeSet::new();
    while let Some(address) = pending.pop_first() {
        if !done.insert(address) {
            continue;
        }
        let node = physical_node(disk, address)?;
        for (view, row) in views.iter().zip(&mut plan.views) {
            if row.nodes.contains(&address) {
                continue;
            }
            let Some(resolved) = mapping(disk, view.volume.omap, node.oid, view.volume.xid)? else {
                continue;
            };
            if resolved.address()? != Some(address) {
                continue;
            }
            let compare = if node.count != 0
                && prefix(node.entry(0)?.0).1 == 9
                && view.volume.features() & 9 != 0
            {
                by_hash
            } else {
                by_journal_key
            };
            let Some(path) = view.tree().confirm(disk, &node, compare)? else {
                plan.refusals.push(format!(
                    "stale omap mapping: view {} (xid {}), oid {}, block {:#x} is unreachable",
                    view.name, view.volume.xid.0, node.oid.0, address.0
                ));
                continue;
            };
            for address in path {
                if row.nodes.insert(address) {
                    row.closure_nodes.insert(address);
                    pending.insert(address);
                }
            }
        }
    }
    inspect_markers(disk, views.last().unwrap(), &done, &mut plan)?;
    Ok(plan)
}

fn physical_node(disk: &mut Disk, address: PAddr) -> Result<Node> {
    let raw = disk.raw(address)?;
    Node::read(
        disk,
        address,
        u32le(&raw, 24) & 0xffff == 2,
        Spec {
            subtype: 14,
            storage: 0,
            fixed: None,
        },
    )
}

struct Entry {
    key: Vec<u8>,
    value_len: usize,
    child: Option<Oid>,
}

struct Shape {
    left: Vec<Entry>,
    right: Vec<Entry>,
}

fn project_edits(
    disk: &mut Disk,
    view: &View,
    file: &FileVersion,
    plan: &mut ViewPlan,
) -> Result<()> {
    let tree = view.tree();
    let mut root = tree.root(disk)?;
    let mut candidates = BTreeMap::new();
    for &address in &plan.nodes {
        let node = physical_node(disk, address)?;
        if node.address != root.address {
            candidates.insert((node.level, node.oid), node);
        }
    }
    let mut shapes = BTreeMap::new();
    for node in candidates.values() {
        let mut left = projected_entries(node, file, &shapes)?;
        let right = if fits(&left, false) {
            Vec::new()
        } else {
            plan.new_nodes += 1;
            split(&mut left, node.address)?
        };
        if left.is_empty() {
            plan.removed.insert(node.address);
        }
        shapes.insert(node.oid, Shape { left, right });
    }
    let mut entries = projected_entries(&root, file, &shapes)?;
    while let [Entry {
        child: Some(only), ..
    }] = entries.as_slice()
    {
        let child = tree.node(disk, *only, Some(root.level - 1))?;
        let child_entries = projected_entries(&child, file, &shapes)?;
        if !fits(&child_entries, true) {
            break;
        }
        plan.nodes.insert(child.address);
        plan.removed.insert(child.address);
        root = child;
        entries = child_entries;
    }
    if !fits(&entries, true) {
        split(&mut entries, root.address)?;
        plan.new_nodes += 2;
    }
    Ok(())
}

fn fits(entries: &[Entry], root: bool) -> bool {
    let used: usize = entries
        .iter()
        .map(|entry| 8 + entry.key.len() + entry.value_len)
        .sum();
    56 + used + 40 * usize::from(root) <= BLOCK as usize
}

fn split(entries: &mut Vec<Entry>, address: PAddr) -> Result<Vec<Entry>> {
    let right = entries.split_off(entries.len() / 2);
    require(
        !entries.is_empty() && fits(entries, false) && fits(&right, false),
        &format!("planned B-tree split cannot fit block {:#x}", address.0),
    )?;
    Ok(right)
}

fn projected_entries(
    node: &Node,
    file: &FileVersion,
    shapes: &BTreeMap<Oid, Shape>,
) -> Result<Vec<Entry>> {
    let mut result = Vec::new();
    let deleted = file.deleted.get(&node.address);
    for i in 0..node.count {
        let (key, value) = node.entry(i)?;
        if node.level == 0 {
            if !deleted.is_some_and(|set| set.contains(key)) {
                result.push(Entry {
                    key: key.to_vec(),
                    value_len: value.len(),
                    child: None,
                });
            }
            continue;
        }
        let oid = Oid(u64le(value, 0));
        let Some(shape) = shapes.get(&oid) else {
            result.push(Entry {
                key: key.to_vec(),
                value_len: 8,
                child: Some(oid),
            });
            continue;
        };
        if let Some(entry) = shape.left.first() {
            result.push(Entry {
                key: entry.key.clone(),
                value_len: 8,
                child: Some(oid),
            });
        }
        if let Some(entry) = shape.right.first() {
            result.push(Entry {
                key: entry.key.clone(),
                value_len: 8,
                child: None,
            });
        }
    }
    Ok(result)
}

fn inspect_markers(
    disk: &mut Disk,
    live: &View,
    replaced: &BTreeSet<PAddr>,
    plan: &mut Plan,
) -> Result<()> {
    let tree = Tree {
        root: Oid(live.volume.omap.0),
        xid: live.volume.xid,
        omap: None,
        spec: Spec {
            subtype: 11,
            storage: 0x40000000,
            fixed: Some((16, 16)),
        },
    };
    for address in replaced {
        let node = physical_node(disk, *address)?;
        let key = pair_key(node.oid.0, node.xid.0);
        let mut before = node.xid;
        let mut predecessor = None;
        while before.0 > 0 {
            let previous = mapping(disk, live.volume.omap, node.oid, Xid(before.0 - 1))?;
            let Some(previous) = previous else {
                break;
            };
            if previous.address()?.is_none_or(|a| !replaced.contains(&a)) {
                predecessor = Some(previous);
                break;
            }
            before = previous.xid;
        }
        if let Some(previous) = predecessor.filter(|m| m.flags & 1 == 0) {
            plan.markers.push(Marker {
                oid: node.oid,
                xid: node.xid,
                neighbor_xid: previous.xid,
                action: "hide_older_mapping",
            });
        }
        if predecessor.is_none() {
            let next = tree.successor(disk, &key, pair)?;
            if let Some((key, _)) =
                next.filter(|(key, val)| u64le(key, 0) == node.oid.0 && u32le(val, 0) & 1 != 0)
            {
                let next = Xid(u64le(&key, 8));
                plan.markers.push(Marker {
                    oid: node.oid,
                    xid: node.xid,
                    neighbor_xid: next,
                    action: "following_deleted_marker_without_predecessor",
                });
                plan.refusals.push(format!("oid {} mapping xid {} followed by an Apple deleted marker at xid {} without an older mapping",
                    node.oid.0, node.xid.0, next.0));
            }
        }
    }
    Ok(())
}
