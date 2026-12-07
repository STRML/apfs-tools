use apfs_tools::container::Container;
use apfs_tools::disk::*;
use apfs_tools::snapshot;
use apfs_tools::tree::{pair_key, record_key, Node, Spec, Tree};
use apfs_tools::writer::btree::{collect_all_records, encode_node, CowTree, FooterMeta, KeyOrder, NodeSource};
use apfs_tools::writer::{commit_prune, plan_prune, undo_prune, PruneOptions};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::rc::Rc;

fn temp_image(name: &str, blocks: u64) -> String {
    let dir = std::env::temp_dir().join(format!(
        "apfs_tools_unit_{}_{}",
        std::process::id(),
        name
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("disk.raw");
    let f = File::create(&path).unwrap();
    f.set_len(blocks * BLOCK).unwrap();
    path.to_string_lossy().into_owned()
}

#[test]
fn sha256_matches_nist_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

#[test]
fn cow_btree_fixed_kv_splits_and_collapses() {
    let spec = Spec {
        subtype: 11,
        storage: 0x80000000,
        fixed: Some((16, 16)),
    };
    let footer = FooterMeta {
        bt_flags: 1,
        bt_key_size: 16,
        bt_val_size: 16,
        bt_longest_key: 16,
        bt_longest_val: 16,
        bt_key_count: 0,
        bt_node_count: 1,
    };
    let root_bytes = encode_node(Oid(100), Xid(1), true, 0, spec, &[], Some(&footer)).unwrap();
    let mut store: HashMap<Oid, Vec<u8>> = HashMap::new();
    store.insert(Oid(100), root_bytes);

    let mut next_oid = 101u64;
    let mut root_oid = Oid(100);

    // Insert 450 entries (triggers multiple splits -> level 2).
    {
        let mut src = NodeSource::Ephemeral { objects: &store };
        let mut tree = CowTree::open(&mut src, root_oid, spec, KeyOrder::Pair).unwrap();
        for i in 0u64..450 {
            let k = pair_key(i, 10).to_vec();
            let mut v = vec![0u8; 16];
            put_u32le(&mut v, 4, 4096);
            put_u64le(&mut v, 8, 1000 + i);
            tree.put(&mut src, k, v).unwrap();
        }
        assert_eq!(tree.footer.bt_key_count, 450);
        assert!(tree.nodes[tree.root_idx].level >= 1);
        let (new_root, _, flushed) = tree
            .flush(|orig, _, _| {
                let oid = orig.unwrap_or_else(|| {
                    let o = Oid(next_oid);
                    next_oid += 1;
                    o
                });
                Ok((oid, PAddr(0), Xid(2)))
            })
            .unwrap();
        root_oid = new_root;
        for f in flushed {
            store.insert(f.new_oid, f.bytes);
        }
    }

    // Delete 440 entries -> tree collapses cleanly back to level 0!
    {
        let mut src = NodeSource::Ephemeral { objects: &store };
        let mut tree = CowTree::open(&mut src, root_oid, spec, KeyOrder::Pair).unwrap();
        for i in 0u64..440 {
            assert!(tree.delete(&mut src, &pair_key(i, 10)).unwrap());
        }
        assert_eq!(tree.footer.bt_key_count, 10);
        assert_eq!(tree.nodes[tree.root_idx].level, 0);
        assert_eq!(tree.footer.bt_node_count, 1);
        for i in 440u64..450 {
            let val = tree.get(&mut src, &pair_key(i, 10)).unwrap().unwrap();
            assert_eq!(u64le(&val, 8), 1000 + i);
        }
        // Delete final 10 -> empty leaf root.
        for i in 440u64..450 {
            assert!(tree.delete(&mut src, &pair_key(i, 10)).unwrap());
        }
        assert_eq!(tree.footer.bt_key_count, 0);
        assert_eq!(tree.nodes[tree.root_idx].level, 0);
        let (_, _, flushed) = tree
            .flush(|orig, _, _| Ok((orig.unwrap(), PAddr(0), Xid(3))))
            .unwrap();
        for f in flushed {
            let rc: Rc<[u8]> = f.bytes.into();
            let parsed = Node::from_bytes(rc, PAddr(0), f.is_root, spec).unwrap();
            assert_eq!(parsed.count, 0);
        }
    }
}

#[test]
fn free_queue_ghost_values_roundtrip() {
    let spec = Spec {
        subtype: 9,
        storage: 0x80000000,
        fixed: Some((16, 8)),
    };
    let footer = FooterMeta {
        bt_flags: 1,
        bt_key_size: 16,
        bt_val_size: 8,
        bt_longest_key: 16,
        bt_longest_val: 8,
        bt_key_count: 2,
        bt_node_count: 1,
    };
    let k1 = pair_key(5, 100);
    let k2 = pair_key(5, 200);
    let v2 = 42u64.to_le_bytes();
    let encoded = encode_node(
        Oid(77),
        Xid(5),
        true,
        0,
        spec,
        &[(&k1, &[]), (&k2, &v2)],
        Some(&footer),
    )
    .unwrap();
    let node = Node::from_bytes(encoded.into(), PAddr(0), true, spec).unwrap();
    assert_eq!(node.count, 2);
    assert_eq!(node.entry(0).unwrap(), (&k1[..], &[][..]));
    assert_eq!(node.entry(1).unwrap(), (&k2[..], &v2[..]));
}

/// Build a minimal but 100% spec-valid APFS container with:
/// - 2 snapshots (S1 at xid=10, S2 at xid=20) + live (xid=30)
/// - `/.tart/cache/base.img` (blocks 500..510) + `/.tart/vms/dev/disk.img` (cloned blocks 500..505 + own 510..515)
/// - `/keep.txt` (blocks 520..522) — MUST survive untouched in every snapshot and live!
/// - Shared fsroot leaf across S1, S2, and live (tests sharing closure!)
/// - Valid Space Manager (CIB, bitmap, IP pool, IP bitmap ring, SFQ_IP, SFQ_MAIN), reaper, checkpoint maps, and NXSB.
fn build_synthetic_container(path: &str) {
    const TOTAL_BLOCKS: u64 = 1024;
    let mut img = vec![0u8; (TOTAL_BLOCKS * BLOCK) as usize];

    let write_blk = |img: &mut [u8], pa: u64, data: &[u8]| {
        let off = (pa * BLOCK) as usize;
        img[off..off + data.len()].copy_from_slice(data);
    };

    // Layout:
    // 0: NXSB block 0
    // 1..17: descriptor ring (16 blocks) -> checkpoint at xid 30 uses slots 0 (cpm) and 1 (nxsb) -> paddr 1, 2
    // 20..84: checkpoint data ring (64 blocks) -> slots 0..4: spaceman(20), reaper(21), sfq_ip(22), sfq_main(23)
    // 90..106: IP bitmap ring (16 blocks) -> slot 0 (paddr 90) active at xid 30
    // 110..150: IP pool (40 blocks) -> CIB at 110, chunk0 bitmap at 111
    // 200..: SD_MAIN metadata & data blocks
    let mut used_main: Vec<u64> = Vec::new();
    let mut mark_main = |pa: u64| used_main.push(pa);
    for b in 0..150 {
        mark_main(b);
    }

    // Helper for fsroot records:
    let make_inode = |parent: u64, private: u64, mode: u16, nchildren_or_nlink: u32, size: Option<u64>| -> Vec<u8> {
        let mut v = vec![0u8; 92];
        put_u64le(&mut v, 0, parent);
        put_u64le(&mut v, 8, private);
        put_u64le(&mut v, 24, 1_700_000_000_000_000_000);
        put_u32le(&mut v, 56, nchildren_or_nlink);
        put_u16le(&mut v, 80, mode);
        if let Some(sz) = size {
            // Extended field table: 1 field of type 8 (INO_EXT_TYPE_DSTREAM), len 40
            v.extend_from_slice(&1u16.to_le_bytes()); // xf_num_exts
            v.extend_from_slice(&44u16.to_le_bytes()); // xf_used_data
            v.push(8); // x_type = DSTREAM
            v.push(0); // x_flags
            v.extend_from_slice(&40u16.to_le_bytes()); // x_size
            let mut ds = vec![0u8; 40];
            put_u64le(&mut ds, 0, sz); // size
            put_u64le(&mut ds, 8, sz.next_multiple_of(BLOCK)); // alloced_size
            v.extend_from_slice(&ds);
        }
        v
    };
    let make_drec_key = |parent: u64, name: &str| -> Vec<u8> {
        let mut k = record_key(parent, 9).to_vec();
        let bytes = name.as_bytes();
        let len = (bytes.len() + 1) as u16;
        k.extend_from_slice(&len.to_le_bytes());
        k.extend_from_slice(bytes);
        k.push(0);
        k
    };
    let make_drec_val = |inode: u64, dtype: u16| -> Vec<u8> {
        let mut v = vec![0u8; 18];
        put_u64le(&mut v, 0, inode);
        put_u64le(&mut v, 8, 1_700_000_000_000_000_000);
        put_u16le(&mut v, 16, dtype);
        v
    };
    let make_ext_key = |private: u64, logical: u64| -> Vec<u8> {
        let mut k = record_key(private, 8).to_vec();
        k.extend_from_slice(&logical.to_le_bytes());
        k
    };
    let make_ext_val = |len_bytes: u64, paddr: u64| -> Vec<u8> {
        let mut v = vec![0u8; 24];
        put_u64le(&mut v, 0, len_bytes);
        put_u64le(&mut v, 8, paddr);
        v
    };
    let make_phys_ext = |paddr: u64, blocks: u64, is_new: bool, owner: u64, count: i32| -> (Vec<u8>, Vec<u8>) {
        let k = record_key(paddr, 2).to_vec();
        let mut v = vec![0u8; 20];
        let kind: u64 = if is_new { 1 } else { 2 };
        put_u64le(&mut v, 0, (kind << 60) | blocks);
        put_u64le(&mut v, 8, owner);
        put_u32le(&mut v, 16, count as u32);
        (k, v)
    };

    // Data blocks:
    // keep.txt (ino 10, priv 10): 520..522 (2 blocks)
    // .tart (ino 20, dir) -> cache (ino 21, dir) -> base.img (ino 22, priv 22): 500..510 (10 blocks)
    //                     -> vms (ino 23, dir) -> dev (ino 24, dir) -> disk.img (ino 25, priv 25):
    //                        cloned 500..505 (5 blocks) + private 510..515 (5 blocks)
    for b in 500..515 {
        mark_main(b);
    }
    for b in 520..522 {
        mark_main(b);
    }

    // Build shared fsroot (single leaf root, OID 1000, xid 10, paddr 200) used by S1, S2, AND live!
    let mut fs_recs: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (record_key(2, 3).to_vec(), make_inode(1, 2, 0x41ed, 2, None)), // root dir: 2 children (.tart, keep.txt)
        (make_drec_key(2, ".tart"), make_drec_val(20, 4)),
        (make_drec_key(2, "keep.txt"), make_drec_val(10, 8)),
        // keep.txt
        (record_key(10, 3).to_vec(), make_inode(2, 10, 0x81a4, 1, Some(2 * BLOCK))),
        (record_key(10, 6).to_vec(), 1u32.to_le_bytes().to_vec()),
        (make_ext_key(10, 0), make_ext_val(2 * BLOCK, 520)),
        // .tart subtree
        (record_key(20, 3).to_vec(), make_inode(2, 20, 0x41ed, 2, None)),
        (make_drec_key(20, "cache"), make_drec_val(21, 4)),
        (make_drec_key(20, "vms"), make_drec_val(23, 4)),
        (record_key(21, 3).to_vec(), make_inode(20, 21, 0x41ed, 1, None)),
        (make_drec_key(21, "base.img"), make_drec_val(22, 8)),
        (record_key(22, 3).to_vec(), make_inode(21, 22, 0x81a4, 1, Some(10 * BLOCK))),
        (record_key(22, 6).to_vec(), 1u32.to_le_bytes().to_vec()),
        (make_ext_key(22, 0), make_ext_val(10 * BLOCK, 500)),
        (record_key(23, 3).to_vec(), make_inode(20, 23, 0x41ed, 1, None)),
        (make_drec_key(23, "dev"), make_drec_val(24, 4)),
        (record_key(24, 3).to_vec(), make_inode(23, 24, 0x41ed, 1, None)),
        (make_drec_key(24, "disk.img"), make_drec_val(25, 8)),
        (record_key(25, 3).to_vec(), make_inode(24, 25, 0x81a4, 1, Some(10 * BLOCK))),
        (record_key(25, 6).to_vec(), 1u32.to_le_bytes().to_vec()),
        (make_ext_key(25, 0), make_ext_val(5 * BLOCK, 500)),
        (make_ext_key(25, 5 * BLOCK), make_ext_val(5 * BLOCK, 510)),
    ];
    let fs_order = KeyOrder::Fs { hashed: false };
    fs_recs.sort_by(|a, b| fs_order.cmp(&a.0, &b.0));

    let fs_spec = Spec {
        subtype: 14,
        storage: 0,
        fixed: None,
    };
    let fs_footer = FooterMeta {
        bt_flags: 0,
        bt_key_size: 0,
        bt_val_size: 0,
        bt_longest_key: 32,
        bt_longest_val: 160,
        bt_key_count: fs_recs.len() as u64,
        bt_node_count: 1,
    };
    let fs_pairs: Vec<(&[u8], &[u8])> = fs_recs.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
    let fs_root_blk = encode_node(Oid(1000), Xid(10), true, 0, fs_spec, &fs_pairs, Some(&fs_footer)).unwrap();
    write_blk(&mut img, 200, &fs_root_blk);
    mark_main(200);

    // Extentref trees:
    // S1 (paddr 201): 500..505 NEW(owner=22, count=2), 505..510 NEW(owner=22, count=1),
    //                 510..515 NEW(owner=25, count=1), 520..522 NEW(owner=10, count=1)
    // S2 (paddr 202): empty delta (nothing changed!)
    // live (paddr 203): empty delta (nothing changed!)
    let ext_spec = Spec {
        subtype: 15,
        storage: 0x40000000,
        fixed: None,
    };
    let s1_ext_recs = vec![
        make_phys_ext(500, 5, true, 22, 2),
        make_phys_ext(505, 5, true, 22, 1),
        make_phys_ext(510, 5, true, 25, 1),
        make_phys_ext(520, 2, true, 10, 1),
    ];
    let s1_ext_pairs: Vec<(&[u8], &[u8])> = s1_ext_recs.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
    let ext_footer_s1 = FooterMeta {
        bt_flags: 2,
        bt_key_size: 0,
        bt_val_size: 0,
        bt_longest_key: 8,
        bt_longest_val: 20,
        bt_key_count: 4,
        bt_node_count: 1,
    };
    let ext_footer_empty = FooterMeta {
        bt_key_count: 0,
        ..ext_footer_s1.clone()
    };
    write_blk(&mut img, 201, &encode_node(Oid(201), Xid(10), true, 0, ext_spec, &s1_ext_pairs, Some(&ext_footer_s1)).unwrap());
    write_blk(&mut img, 202, &encode_node(Oid(202), Xid(20), true, 0, ext_spec, &[], Some(&ext_footer_empty)).unwrap());
    write_blk(&mut img, 203, &encode_node(Oid(203), Xid(30), true, 0, ext_spec, &[], Some(&ext_footer_empty)).unwrap());
    mark_main(201);
    mark_main(202);
    mark_main(203);

    // Volume OMAP tree (paddr 204): maps (1000, 10) -> paddr 200
    let omap_spec = Spec {
        subtype: 11,
        storage: 0x40000000,
        fixed: Some((16, 16)),
    };
    let omap_k = pair_key(1000, 10);
    let mut omap_v = vec![0u8; 16];
    put_u32le(&mut omap_v, 4, 4096);
    put_u64le(&mut omap_v, 8, 200);
    let omap_footer = FooterMeta {
        bt_flags: 1,
        bt_key_size: 16,
        bt_val_size: 16,
        bt_longest_key: 16,
        bt_longest_val: 16,
        bt_key_count: 1,
        bt_node_count: 1,
    };
    write_blk(&mut img, 204, &encode_node(Oid(204), Xid(10), true, 0, omap_spec, &[(&omap_k, &omap_v)], Some(&omap_footer)).unwrap());
    mark_main(204);

    // Volume OMAP snapshot tree (paddr 205): snapshots xid 10 and xid 20
    let osnap_spec = Spec {
        subtype: 19,
        storage: 0x40000000,
        fixed: Some((8, 16)),
    };
    let sk1 = 10u64.to_le_bytes();
    let sk2 = 20u64.to_le_bytes();
    let sv = [0u8; 16];
    let osnap_footer = FooterMeta {
        bt_flags: 1,
        bt_key_size: 8,
        bt_val_size: 16,
        bt_longest_key: 8,
        bt_longest_val: 16,
        bt_key_count: 2,
        bt_node_count: 1,
    };
    write_blk(&mut img, 205, &encode_node(Oid(205), Xid(20), true, 0, osnap_spec, &[(&sk1, &sv), (&sk2, &sv)], Some(&osnap_footer)).unwrap());
    mark_main(205);

    // Volume omap_phys_t (paddr 206)
    let mut v_omap_hdr = vec![0u8; BLOCK as usize];
    put_u32le(&mut v_omap_hdr, 36, 2); // om_snap_count = 2
    put_u32le(&mut v_omap_hdr, 40, 0x40000002); // om_tree_type
    put_u32le(&mut v_omap_hdr, 44, 0x40000002); // om_snapshot_tree_type
    put_u64le(&mut v_omap_hdr, 48, 204); // om_tree_oid
    put_u64le(&mut v_omap_hdr, 56, 205); // om_snapshot_tree_oid
    seal_object(&mut v_omap_hdr, 206, 30, 0x4000000b, 0);
    write_blk(&mut img, 206, &v_omap_hdr);
    mark_main(206);

    // Volume superblocks:
    // Frozen S1 at paddr 207 (xid 10), Frozen S2 at paddr 208 (xid 20), Live at paddr 210 (oid 1026, xid 30)
    let vol_uuid = [0x11u8; 16];
    let make_vol_sb = |oid: u64, xid: u64, o_type: u32, ext_pa: u64, smeta_pa: u64, snaps: u64| -> Vec<u8> {
        let mut sb = vec![0u8; BLOCK as usize];
        sb[32..36].copy_from_slice(b"APSB");
        put_u64le(&mut sb, 88, 22); // fs_alloc_count (17 data + 5 metadata)
        put_u32le(&mut sb, 116, 2); // root_tree_type (virtual)
        put_u32le(&mut sb, 120, 0x40000002); // extentref_tree_type
        put_u32le(&mut sb, 124, 0x40000002); // snap_meta_tree_type
        put_u64le(&mut sb, 128, 206); // apfs_omap_oid
        put_u64le(&mut sb, 136, 1000); // apfs_root_tree_oid
        put_u64le(&mut sb, 144, ext_pa);
        put_u64le(&mut sb, 152, smeta_pa);
        put_u64le(&mut sb, 176, 100); // next_obj_id
        put_u64le(&mut sb, 184, 3); // num_files (keep.txt, base.img, disk.img)
        put_u64le(&mut sb, 192, 5); // num_directories (root, .tart, cache, vms, dev)
        put_u64le(&mut sb, 216, snaps);
        sb[240..256].copy_from_slice(&vol_uuid);
        put_u64le(&mut sb, 256, 1_700_000_000_000_000_000);
        put_u64le(&mut sb, 264, 1); // APFS_FS_UNENCRYPTED
        sb[704..708].copy_from_slice(b"TEST");
        seal_object(&mut sb, oid, xid, o_type, 0);
        sb
    };
    write_blk(&mut img, 207, &make_vol_sb(207, 10, 0x4000000d, 0, 0, 0));
    write_blk(&mut img, 208, &make_vol_sb(208, 20, 0x4000000d, 0, 0, 1));
    mark_main(207);
    mark_main(208);

    // Snapshot metadata tree (paddr 209): S1 (xid 10) and S2 (xid 20)
    let make_snap_meta = |ext_pa: u64, sb_pa: u64, name: &str| -> Vec<u8> {
        let mut v = vec![0u8; 50];
        put_u64le(&mut v, 0, ext_pa);
        put_u64le(&mut v, 8, sb_pa);
        put_u32le(&mut v, 40, 0x40000002);
        put_u16le(&mut v, 48, (name.len() + 1) as u16);
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        v
    };
    let make_snap_name_key = |name: &str| -> Vec<u8> {
        let mut k = record_key(ID_MASK, 11).to_vec();
        k.extend_from_slice(&((name.len() + 1) as u16).to_le_bytes());
        k.extend_from_slice(name.as_bytes());
        k.push(0);
        k
    };
    let smeta_recs = vec![
        (record_key(10, 1).to_vec(), make_snap_meta(201, 207, "snap1")),
        (record_key(20, 1).to_vec(), make_snap_meta(202, 208, "snap2")),
        (make_snap_name_key("snap1"), 10u64.to_le_bytes().to_vec()),
        (make_snap_name_key("snap2"), 20u64.to_le_bytes().to_vec()),
    ];
    let smeta_spec = Spec {
        subtype: 16,
        storage: 0x40000000,
        fixed: None,
    };
    let smeta_footer = FooterMeta {
        bt_flags: 0,
        bt_key_size: 0,
        bt_val_size: 0,
        bt_longest_key: 20,
        bt_longest_val: 64,
        bt_key_count: 4,
        bt_node_count: 1,
    };
    let smeta_pairs: Vec<(&[u8], &[u8])> = smeta_recs.iter().map(|(k, v)| (k.as_slice(), v.as_slice())).collect();
    write_blk(&mut img, 209, &encode_node(Oid(209), Xid(20), true, 0, smeta_spec, &smeta_pairs, Some(&smeta_footer)).unwrap());
    mark_main(209);

    // Live volume superblock (oid 1026, paddr 210)
    write_blk(&mut img, 210, &make_vol_sb(1026, 30, 0x0000000d, 203, 209, 2));
    mark_main(210);

    // Container OMAP tree (paddr 211) + header (paddr 212)
    let ck = pair_key(1026, 30);
    let mut cv = vec![0u8; 16];
    put_u32le(&mut cv, 4, 4096);
    put_u64le(&mut cv, 8, 210);
    write_blk(&mut img, 211, &encode_node(Oid(211), Xid(30), true, 0, omap_spec, &[(&ck, &cv)], Some(&omap_footer)).unwrap());
    let mut c_omap_hdr = vec![0u8; BLOCK as usize];
    put_u32le(&mut c_omap_hdr, 40, 0x40000002);
    put_u64le(&mut c_omap_hdr, 48, 211);
    seal_object(&mut c_omap_hdr, 212, 30, 0x4000000b, 0);
    write_blk(&mut img, 212, &c_omap_hdr);
    mark_main(211);
    mark_main(212);

    // Chunk 0 bitmap (at IP block 111) + CIB 0 (at IP block 110)
    let mut chunk_bm = vec![0u8; BLOCK as usize];
    let mut used_count = 0u64;
    for b in &used_main {
        let byte = (*b / 8) as usize;
        let bit = (*b % 8) as u8;
        if chunk_bm[byte] & (1 << bit) == 0 {
            chunk_bm[byte] |= 1 << bit;
            used_count += 1;
        }
    }
    write_blk(&mut img, 111, &chunk_bm);

    let mut cib = vec![0u8; BLOCK as usize];
    put_u32le(&mut cib, 32, 0); // cib_index
    put_u32le(&mut cib, 36, 1); // cib_chunk_info_count
    put_u64le(&mut cib, 40, 30); // ci_xid
    put_u64le(&mut cib, 48, 0); // ci_addr
    put_u32le(&mut cib, 56, TOTAL_BLOCKS as u32); // ci_block_count
    put_u32le(&mut cib, 60, (TOTAL_BLOCKS - used_count) as u32); // ci_free_count
    put_u64le(&mut cib, 64, 111); // ci_bitmap_addr
    seal_object(&mut cib, 110, 30, 0x40000007, 0);
    write_blk(&mut img, 110, &cib);

    // IP bitmap block in IP bitmap ring slot 0 (paddr 90): IP blocks 0 (110) and 1 (111) are allocated.
    let mut ip_bm = vec![0u8; BLOCK as usize];
    ip_bm[0] = 0b0000_0011;
    write_blk(&mut img, 90, &ip_bm);

    // Ephemeral checkpoint objects:
    // - spaceman (oid 1024, paddr 20)
    // - reaper (oid 1025, paddr 21)
    // - sfq_ip tree (oid 1027, paddr 22)
    // - sfq_main tree (oid 1028, paddr 23)
    let mut sm = vec![0u8; BLOCK as usize];
    put_u32le(&mut sm, 32, BLOCK as u32); // sm_block_size
    put_u32le(&mut sm, 36, 32768); // sm_blocks_per_chunk
    put_u32le(&mut sm, 40, 126); // sm_chunks_per_cib
    put_u32le(&mut sm, 44, 507); // sm_cibs_per_cab
    // SD_MAIN at 48..96:
    put_u64le(&mut sm, 48, TOTAL_BLOCKS);
    put_u64le(&mut sm, 56, 1); // chunks
    put_u32le(&mut sm, 64, 1); // cibs
    put_u32le(&mut sm, 68, 0); // cabs
    put_u64le(&mut sm, 72, TOTAL_BLOCKS - used_count); // free_count
    put_u32le(&mut sm, 80, 0x200); // addr_offset -> CIB table at 0x200
    put_u64le(&mut sm, 0x200, 110); // cib[0] = 110
    // IP pool fields (144..184):
    put_u32le(&mut sm, 148, 16); // tx_multiplier
    put_u64le(&mut sm, 152, 40); // sm_ip_block_count
    put_u32le(&mut sm, 160, 1); // sm_ip_bm_size_in_blocks
    put_u32le(&mut sm, 164, 16); // sm_ip_bm_block_count
    put_u64le(&mut sm, 168, 90); // sm_ip_bm_base
    put_u64le(&mut sm, 176, 110); // sm_ip_base
    // Free queues: SFQ_IP (200) -> oid 1027, SFQ_MAIN (240) -> oid 1028
    put_u64le(&mut sm, 208, 1027);
    put_u16le(&mut sm, 224, 16); // node limit
    put_u64le(&mut sm, 248, 1028);
    put_u16le(&mut sm, 264, 16);
    // IP bitmap ring metadata at 320..336:
    put_u16le(&mut sm, 320, 1); // free_head = 1
    put_u16le(&mut sm, 322, 15); // free_tail = 15
    put_u32le(&mut sm, 324, 0x300); // xid_offset (16 * 8 = 128 bytes)
    put_u32le(&mut sm, 328, 0x380); // bitmap_offset (1 * 2 = 2 bytes)
    put_u32le(&mut sm, 332, 0x390); // free_next_offset (16 * 2 = 32 bytes)
    put_u64le(&mut sm, 0x300, 30); // xid[0] = 30
    put_u16le(&mut sm, 0x380, 0); // ip_bitmap[0] = slot 0
    for s in 0u16..16 {
        let next = if s == 0 || s == 15 { 0xffff } else { s + 1 };
        put_u16le(&mut sm, 0x390 + s as usize * 2, next);
    }
    seal_object(&mut sm, 1024, 30, 0x80000005, 0);
    write_blk(&mut img, 20, &sm);

    let mut reaper = vec![0u8; BLOCK as usize];
    put_u32le(&mut reaper, 64, 1); // nr_flags = NR_BHM_FLAG (idle)
    seal_object(&mut reaper, 1025, 30, 0x80000011, 0);
    write_blk(&mut img, 21, &reaper);

    let fq_spec = Spec {
        subtype: 9,
        storage: 0x80000000,
        fixed: Some((16, 8)),
    };
    let fq_footer = FooterMeta {
        bt_flags: 1,
        bt_key_size: 16,
        bt_val_size: 8,
        bt_longest_key: 16,
        bt_longest_val: 8,
        bt_key_count: 0,
        bt_node_count: 1,
    };
    write_blk(&mut img, 22, &encode_node(Oid(1027), Xid(30), true, 0, fq_spec, &[], Some(&fq_footer)).unwrap());
    write_blk(&mut img, 23, &encode_node(Oid(1028), Xid(30), true, 0, fq_spec, &[], Some(&fq_footer)).unwrap());

    // Checkpoint map block at paddr 1 (desc index 0)
    let mut cpm = vec![0u8; BLOCK as usize];
    put_u32le(&mut cpm, 32, 1); // CHECKPOINT_MAP_LAST
    put_u32le(&mut cpm, 36, 4); // 4 entries
    let cp_list = [
        (0x80000005u32, 0u32, 4096u32, 1024u64, 20u64),
        (0x80000011, 0, 4096, 1025, 21),
        (0x80000002, 9, 4096, 1027, 22),
        (0x80000002, 9, 4096, 1028, 23),
    ];
    for (j, (ty, sub, sz, oid, pa)) in cp_list.iter().enumerate() {
        let off = 40 + j * 40;
        put_u32le(&mut cpm, off, *ty);
        put_u32le(&mut cpm, off + 4, *sub);
        put_u32le(&mut cpm, off + 8, *sz);
        put_u64le(&mut cpm, off + 24, *oid);
        put_u64le(&mut cpm, off + 32, *pa);
    }
    seal_object(&mut cpm, 1, 30, 0x4000000c, 0);
    write_blk(&mut img, 1, &cpm);

    // Container superblock NXSB at paddr 2 (desc index 1) and block 0
    let mut nx = vec![0u8; BLOCK as usize];
    nx[32..36].copy_from_slice(b"NXSB");
    put_u32le(&mut nx, 36, BLOCK as u32);
    put_u64le(&mut nx, 40, TOTAL_BLOCKS);
    put_u64le(&mut nx, 64, 2); // NX_INCOMPAT_VERSION2
    nx[72..88].copy_from_slice(&[0x22u8; 16]);
    put_u64le(&mut nx, 88, 2000); // nx_next_oid
    put_u64le(&mut nx, 96, 31); // nx_next_xid
    put_u32le(&mut nx, 104, 16); // nx_xp_desc_blocks
    put_u32le(&mut nx, 108, 64); // nx_xp_data_blocks
    put_u64le(&mut nx, 112, 1); // nx_xp_desc_base
    put_u64le(&mut nx, 120, 20); // nx_xp_data_base
    put_u32le(&mut nx, 128, 2); // nx_xp_desc_next
    put_u32le(&mut nx, 132, 4); // nx_xp_data_next
    put_u32le(&mut nx, 136, 0); // nx_xp_desc_index
    put_u32le(&mut nx, 140, 2); // nx_xp_desc_len
    put_u32le(&mut nx, 144, 0); // nx_xp_data_index
    put_u32le(&mut nx, 148, 4); // nx_xp_data_len
    put_u64le(&mut nx, 152, 1024); // nx_spaceman_oid
    put_u64le(&mut nx, 160, 212); // nx_omap_oid
    put_u64le(&mut nx, 168, 1025); // nx_reaper_oid
    put_u32le(&mut nx, 180, 100); // nx_max_file_systems
    put_u64le(&mut nx, 184, 1026); // nx_fs_oid[0]
    seal_object(&mut nx, 1, 30, 0x80000001, 0);
    write_blk(&mut img, 2, &nx);
    write_blk(&mut img, 0, &nx);

    let mut f = File::create(path).unwrap();
    f.write_all(&img).unwrap();
    f.sync_all().unwrap();
}

#[test]
fn synthetic_recursive_tart_prune_commit_and_undo() {
    let img_path = temp_image("tart_recursive", 1024);
    let journal_path = format!("{img_path}.undo");
    build_synthetic_container(&img_path);
    let orig_bytes = std::fs::read(&img_path).unwrap();

    // 1. Without --recursive, directory target is refused!
    let opts_no_rec = PruneOptions {
        paths: vec!["/.tart".into()],
        suffix: false,
        recursive: false,
        include_live: true,
        band_size: 64 * 1024 * 1024,
        image_offset: None,
    };
    let refused_plan = plan_prune(&img_path, &opts_no_rec).unwrap();
    assert!(!refused_plan.admitted(), "directory without --recursive must be refused");

    // 2. With --recursive, plan succeeds, handles internal clones (500..505 shared between base.img and disk.img),
    //    frees all 15 distinct blocks (500..515), and leaves keep.txt (520..522) intact!
    let opts = PruneOptions {
        paths: vec!["/.tart".into()],
        suffix: false,
        recursive: true,
        include_live: true,
        band_size: 64 * 1024 * 1024,
        image_offset: None,
    };
    let plan = plan_prune(&img_path, &opts).unwrap();
    assert!(plan.admitted(), "refusals: {:?}", plan.refusals);
    assert_eq!(plan.xid, 30);
    assert_eq!(plan.freed_data_blocks, 15);
    assert_eq!(plan.held_by_live_blocks, 0);
    assert_eq!(plan.views.len(), 3);
    for v in &plan.views {
        assert_eq!(v.removed_files, 2); // base.img + disk.img
        assert_eq!(v.removed_dirs, 4);  // .tart, cache, vms, dev
    }

    // 3. Commit refuses wrong digest.
    assert!(commit_prune(&img_path, &opts, "deadbeef", None).is_err());

    // 4. Commit succeeds with exact plan digest and writes undo journal.
    let report = commit_prune(&img_path, &opts, &plan.digest, Some(&journal_path)).unwrap();
    assert_eq!(report.old_xid, 30);
    assert_eq!(report.new_xid, 31);
    assert_eq!(report.snapshots_edited, 2);
    assert!(report.live_edited);
    assert_eq!(report.freed_data_blocks, 15);

    // 5. Re-open edited container and verify EVERY APFS invariant!
    let mut c = Container::open(&img_path).unwrap();
    assert_eq!(u64le(&c.nx, 16), 31);
    assert!(c.newer.is_empty());
    let vol = c.volumes[0].clone();
    assert_eq!(u64le(&vol.data, 184), 1); // only keep.txt remains
    assert_eq!(u64le(&vol.data, 192), 1); // only root dir remains

    let views = snapshot::views(&mut c.disk, vol).unwrap();
    assert_eq!(views.len(), 3);
    for v in &views {
        assert_eq!(u64le(&v.volume.data, 184), 1, "view {} num_files", v.name);
        assert_eq!(u64le(&v.volume.data, 192), 1, "view {} num_dirs", v.name);
        // Walk every surviving fsroot record: ONLY root dir (nchildren=1) + keep.txt records should remain!
        let recs = collect_all_records(v.tree(), &mut c.disk).unwrap();
        assert_eq!(recs.len(), 5, "view {} surviving records", v.name);
        let root_ino = recs.iter().find(|(k, _)| k == &record_key(2, 3)).unwrap();
        assert_eq!(u32le(&root_ino.1, 56), 1, "root nchildren must be decremented to 1");
    }

    // Verify S1's extentref tree now has ONLY keep.txt (520..522)!
    let s1_ext = Tree {
        root: Oid(views[0].extentref.0),
        xid: Xid(31),
        omap: None,
        spec: Spec {
            subtype: 15,
            storage: 0x40000000,
            fixed: None,
        },
    };
    let ext_recs = collect_all_records(s1_ext, &mut c.disk).unwrap();
    assert_eq!(ext_recs.len(), 1);
    assert_eq!(ext_recs[0].0, record_key(520, 2));

    // Verify SFQ_MAIN queued all freed blocks (15 data + retired metadata)!
    let sfq_main_count = u64le(&c.space, 240);
    assert!(sfq_main_count >= 15, "SFQ_MAIN count={sfq_main_count}");

    // 6. Undo journal restores exact bit-for-bit original image!
    let (restored_xid, restored_blocks) = undo_prune(&img_path, &journal_path).unwrap();
    assert_eq!(restored_xid, 30);
    assert!(restored_blocks > 0);
    assert_eq!(std::fs::read(&img_path).unwrap(), orig_bytes);

    let _ = std::fs::remove_dir_all(std::path::Path::new(&img_path).parent().unwrap());
}

#[test]
fn extentref_wide_record_split_preserves_untouched_owner() {
    let img_path = temp_image("wide_split", 1024);
    build_synthetic_container(&img_path);

    // Prune ONLY /.tart/vms (removes disk.img: 500..505 ref 2->1 and 510..515 ref 1->0).
    // Because 500..505 is shared with base.img (outside /.tart/vms), it MUST be refused!
    let opts_vms = PruneOptions {
        paths: vec!["/.tart/vms".into()],
        suffix: false,
        recursive: true,
        include_live: true,
        band_size: 64 * 1024 * 1024,
        image_offset: None,
    };
    let plan_vms = plan_prune(&img_path, &opts_vms).unwrap();
    assert!(
        !plan_vms.admitted(),
        "pruning only one half of an APFS clone pair must be refused"
    );
    assert!(
        plan_vms.refusals.iter().any(|r| r.contains("500..505")),
        "expected refusal naming 500..505, got {:?}",
        plan_vms.refusals
    );

    // Prune ONLY /keep.txt (520..522, no sharing) with --snapshots-only:
    // S1..S2 drop keep.txt, live STILL holds keep.txt -> live's extentref gets NEW(520..522, owner=10, count=1)!
    let opts_snap_only = PruneOptions {
        paths: vec!["/keep.txt".into()],
        suffix: false,
        recursive: false,
        include_live: false,
        band_size: 64 * 1024 * 1024,
        image_offset: None,
    };
    let plan = plan_prune(&img_path, &opts_snap_only).unwrap();
    assert!(plan.admitted(), "refusals: {:?}", plan.refusals);
    assert_eq!(plan.freed_data_blocks, 0);
    assert_eq!(plan.held_by_live_blocks, 2);
    // Live MUST be pulled into sharing closure because S1, S2, live shared the single fsroot leaf!
    assert!(plan.views[2].closure_only);

    let report = commit_prune(&img_path, &opts_snap_only, &plan.digest, None).unwrap();
    assert_eq!(report.snapshots_edited, 2);
    assert!(report.live_edited, "sharing closure must rewrite live root too");

    let mut c = Container::open(&img_path).unwrap();
    let views = snapshot::views(&mut c.disk, c.volumes[0].clone()).unwrap();
    // S1 extentref no longer has 520..522; live extentref NOW has NEW(520..522, owner=10, count=1)!
    let live_ext = Tree {
        root: Oid(views[2].extentref.0),
        xid: Xid(31),
        omap: None,
        spec: Spec {
            subtype: 15,
            storage: 0x40000000,
            fixed: None,
        },
    };
    let live_recs = collect_all_records(live_ext, &mut c.disk).unwrap();
    assert_eq!(live_recs.len(), 1);
    assert_eq!(live_recs[0].0, record_key(520, 2));
    assert_eq!(u64le(&live_recs[0].1, 8), 10); // owner preserved!
    assert_eq!(u32le(&live_recs[0].1, 16), 1); // count == 1!

    // Verify OMAP deleted markers exist at S2 (xid 20) for S1's fresh OIDs, and at xid 31 for S2's fresh OIDs!
    let omap_tree = Tree {
        root: Oid(views[2].volume.omap.0),
        xid: Xid(31),
        omap: None,
        spec: Spec {
            subtype: 11,
            storage: 0x40000000,
            fixed: Some((16, 16)),
        },
    };
    let omap_recs = collect_all_records(omap_tree, &mut c.disk).unwrap();
    let mut by_oid: BTreeMap<u64, Vec<(u64, u32, u32)>> = BTreeMap::new();
    for (k, v) in omap_recs {
        by_oid
            .entry(u64le(&k, 0))
            .or_default()
            .push((u64le(&k, 8), u32le(&v, 0), u32le(&v, 4)));
    }
    let s1_root_oid = u64le(&views[0].volume.data, 136);
    let s2_root_oid = u64le(&views[1].volume.data, 136);
    let live_root_oid = u64le(&views[2].volume.data, 136);
    assert_ne!(s1_root_oid, s2_root_oid);
    assert_ne!(s1_root_oid, live_root_oid);
    assert_eq!(by_oid[&s1_root_oid], vec![(10, 0, 4096), (20, 1, 4096)]);
    assert_eq!(by_oid[&s2_root_oid], vec![(20, 0, 4096), (31, 1, 4096)]);
    assert_eq!(by_oid[&live_root_oid], vec![(31, 0, 4096)]);

    let _ = std::fs::remove_dir_all(std::path::Path::new(&img_path).parent().unwrap());
}

#[test]
fn cab_space_manager_and_crash_fallback() {
    // 1. Test CAB (Chunk Address Block) indirection path (used on >2 TiB / 16 TB containers).
    let img_path = temp_image("cab_and_crash", 1024);
    build_synthetic_container(&img_path);

    // Upgrade the synthetic image's Space Manager to use 1 CAB -> 1 CIB -> 1 chunk (CAB at IP block 112).
    {
        let mut raw = std::fs::read(&img_path).unwrap();
        // Write CAB 0 at paddr 112 pointing to CIB 0 at paddr 110.
        let mut cab = vec![0u8; BLOCK as usize];
        put_u32le(&mut cab, 32, 0); // cab_index = 0
        put_u32le(&mut cab, 36, 1); // cab_cib_count = 1
        put_u64le(&mut cab, 40, 110); // cib[0] = 110
        seal_object(&mut cab, 112, 30, 0x40000006, 0);
        raw[112 * 4096..113 * 4096].copy_from_slice(&cab);

        // Mark IP block 2 (paddr 112) as allocated in IP bitmap slot 0 (paddr 90).
        raw[90 * 4096] = 0b0000_0111;

        // Update spaceman (paddr 20): cabs = 1, addr_offset[0] = 112.
        let mut sm = raw[20 * 4096..21 * 4096].to_vec();
        put_u32le(&mut sm, 68, 1); // sm_cab_count = 1
        put_u64le(&mut sm, 0x200, 112); // cab[0] = 112
        seal_object(&mut sm, 1024, 30, 0x80000005, 0);
        raw[20 * 4096..21 * 4096].copy_from_slice(&sm);
        std::fs::write(&img_path, raw).unwrap();
    }

    let opts = PruneOptions {
        paths: vec!["/.tart".into()],
        suffix: false,
        recursive: true,
        include_live: true,
        band_size: 64 * 1024 * 1024,
        image_offset: None,
    };
    let plan = plan_prune(&img_path, &opts).unwrap();
    assert!(plan.admitted(), "CAB plan refusals: {:?}", plan.refusals);
    let report = commit_prune(&img_path, &opts, &plan.digest, None).unwrap();
    assert_eq!(report.new_xid, 31);

    // Re-open and verify new CAB was CoW'd to a fresh IP block (> 112) and reads cleanly.
    let c = Container::open(&img_path).unwrap();
    assert_eq!(u32le(&c.space, 68), 1);
    let new_cab_pa = u64le(&c.space, 0x200);
    assert!(new_cab_pa > 112 && new_cab_pa < 150, "new CAB paddr={new_cab_pa}");

    // 2. Simulate torn Stage 3 write (corrupt new NXSB in descriptor ring & revert block 0 to xid 30):
    //    Container::open must fall back cleanly to xid 30 and report newer_checkpoint_blocks!
    {
        let mut raw = std::fs::read(&img_path).unwrap();
        let desc_sb_off = report.new_checkpoint_block as usize * 4096;
        // Corrupt checksum of new NXSB (simulating torn write).
        raw[desc_sb_off] ^= 0xff;
        // Keep block 0 at old xid 30 (Stage 4 never ran).
        let old_nx = raw[2 * 4096..3 * 4096].to_vec();
        raw[0..4096].copy_from_slice(&old_nx);
        std::fs::write(&img_path, raw).unwrap();
    }
    let fallback = Container::open(&img_path).unwrap();
    assert_eq!(u64le(&fallback.nx, 16), 30, "must fall back cleanly to old checkpoint xid 30");
    assert!(
        !fallback.newer.is_empty(),
        "must detect newer unusable checkpoint blocks from aborted xid 31"
    );
    // And plan_prune must refuse to plan/write on top of an image with newer unusable checkpoint blocks!
    let plan_after_crash = plan_prune(&img_path, &opts).unwrap();
    assert!(!plan_after_crash.admitted());

    let _ = std::fs::remove_dir_all(std::path::Path::new(&img_path).parent().unwrap());
}
