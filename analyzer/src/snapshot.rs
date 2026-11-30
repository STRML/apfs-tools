use crate::container::Volume;
use crate::disk::*;
use crate::fs::{name_bytes, View};
use crate::tree::*;
use std::collections::{BTreeMap, BTreeSet};

struct Snapshot {
    name: String,
    superblock: PAddr,
    extentref: PAddr,
}

fn metadata(disk: &mut Disk, volume: &Volume) -> Result<BTreeMap<Xid, Snapshot>> {
    let bytes = &volume.data;
    let root = Oid(u64le(bytes, 152));
    let expected = u64le(bytes, 216);
    let mut snapshots = BTreeMap::new();
    let mut names = BTreeMap::new();
    if root.0 != 0 {
        require(
            u32le(bytes, 124) == 0x40000002,
            "unsupported snapshot metadata tree type",
        )?;
        let tree = Tree {
            root,
            xid: volume.xid,
            omap: None,
            spec: Spec {
                subtype: 16,
                storage: 0x40000000,
                fixed: None,
            },
        };
        tree.walk(disk, None, |_, (key, value)| {
            let (id, kind) = prefix(key);
            let read = || -> Result<()> {
                match kind {
                    1 => {
                        require(
                            key.len() == 8 && value.len() >= 50 && id > 0 && Xid(id) <= volume.xid,
                            "invalid snapshot metadata record",
                        )?;
                        let name = name_bytes(&value[50..], u16le(value, 48) as usize)?;
                        let flags = u32le(value, 44);
                        if flags != 0 {
                            return Err(format!("snapshot {id} metadata flags {flags:#x}"));
                        }
                        let extentref = PAddr(u64le(value, 0));
                        require(
                            extentref.0 == 0 || u32le(value, 40) == 0x40000002,
                            "unsupported snapshot extentref tree type",
                        )?;
                        let snapshot = Snapshot {
                            name: name.to_owned(),
                            superblock: PAddr(u64le(value, 8)),
                            extentref,
                        };
                        require(
                            snapshots.insert(Xid(id), snapshot).is_none(),
                            "duplicate snapshot xid",
                        )?;
                    }
                    11 => {
                        require(
                            id == ID_MASK && key.len() >= 10 && value.len() == 8,
                            "invalid snapshot name record",
                        )?;
                        let name = name_bytes(&key[10..], u16le(key, 8) as usize)?;
                        require(
                            names
                                .insert(name.to_owned(), Xid(u64le(value, 0)))
                                .is_none(),
                            "duplicate snapshot name",
                        )?;
                    }
                    _ => return Err(format!("unknown snapshot record kind {kind}")),
                }
                require(
                    snapshots.len() as u64 <= expected && names.len() as u64 <= expected,
                    "snapshot inventory count",
                )
            };
            let mut read = read;
            read().map_err(|err| format!("{err}, snapshot metadata key 0x{}", hex(key)))
        })?;
    }
    require(
        snapshots.len() as u64 == expected
            && names.len() == snapshots.len()
            && snapshots
                .iter()
                .all(|(xid, s)| names.get(&s.name) == Some(xid)),
        "snapshot inventory disagrees with name index",
    )?;
    Ok(snapshots)
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut result = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(result, "{b:02x}").unwrap();
    }
    result
}

fn omap_snapshots(disk: &mut Disk, header: &[u8], xid: Xid) -> Result<BTreeSet<Xid>> {
    let root = Oid(u64le(header, 56));
    let count = u64::from(u32le(header, 36));
    if root.0 == 0 {
        require(count == 0, "missing omap snapshot tree")?;
        return Ok(BTreeSet::new());
    }
    require(
        u32le(header, 44) == 0x40000002,
        "unsupported omap snapshot tree type",
    )?;
    let tree = Tree {
        root,
        xid,
        omap: None,
        spec: Spec {
            subtype: 19,
            storage: 0x40000000,
            fixed: Some((8, 16)),
        },
    };
    let mut seen = BTreeSet::new();
    tree.walk(disk, None, |_, (key, value)| {
        seen.insert(Xid(u64le(key, 0)));
        let flags = u32le(value, 0);
        if flags != 0 {
            return Err(format!(
                "omap snapshot xid {} pending delete/revert or unsupported flags {flags:#x}",
                u64le(key, 0)
            ));
        }
        require(
            (1..=xid.0).contains(&u64le(key, 0)),
            "invalid omap snapshot xid",
        )
    })?;
    require(seen.len() as u64 == count, "omap snapshot inventory count")?;
    Ok(seen)
}

pub fn views(disk: &mut Disk, mut volume: Volume) -> Result<Vec<View>> {
    let header = omap_header(disk, PAddr(u64le(&volume.data, 128)))?;
    volume.omap = PAddr(u64le(&header, 48));
    let mapped = omap_snapshots(disk, &header, volume.xid)?;
    let snapshots = metadata(disk, &volume)?;
    require(
        snapshots.keys().eq(&mapped),
        "omap snapshots disagree with snapshot metadata",
    )?;
    let mut result = Vec::new();
    for (xid, snapshot) in snapshots {
        let data = disk.object(snapshot.superblock, 13)?;
        require(
            u32le(&data, 24) == 0x4000000d
                && u64le(&data, 8) == snapshot.superblock.0
                && u64le(&data, 16) == xid.0
                && data[240..256] == volume.data[240..256],
            "frozen superblock identity",
        )?;
        let frozen = Volume::load(data, xid, volume.omap)?;
        result.push(View {
            volume: frozen,
            name: snapshot.name,
            extentref: snapshot.extentref,
            live: false,
        });
    }
    let extentref = PAddr(u64le(&volume.data, 144));
    require(
        extentref.0 == 0 || u32le(&volume.data, 120) == 0x40000002,
        "unsupported live extentref tree type",
    )?;
    result.push(View {
        volume,
        name: "live".into(),
        extentref,
        live: true,
    });
    Ok(result)
}
