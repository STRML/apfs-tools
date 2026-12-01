use std::path::Path;
use std::process::Command;

fn fixture(path: &str) -> String {
    let root = std::env::var("APFS_FIXTURES").expect("set APFS_FIXTURES, see README.md");
    let full = format!("{root}/{path}");
    assert!(Path::new(&full).is_file(), "fixture missing: {full}");
    full
}

fn run(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_apfs-analyze"))
        .args(args)
        .arg("--json")
        .output()
        .expect("run apfs-analyze");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 JSON")
}

#[test]
fn time_machine_plan_matches_phase0_oracle() {
    let image = fixture("tm/base.raw");
    let result = run(&[
        "plan-size",
        &image,
        "--suffix",
        "/Data/Users/admin/Data/vm/vm.hds",
    ]);
    assert!(result.contains("\"view_count\":5"), "{result}");
    assert!(result.contains("\"version_count\":3"), "{result}");
    assert!(result.contains("\"freed_now_bytes\":50331648"), "{result}");
    assert!(
        result.contains("\"held_by_live_bytes\":25165824"),
        "{result}"
    );
}

#[test]
fn small_images_report_valid_json_for_info_and_versions() {
    for relative in [
        "matrix/apfs.after__noop.raw",
        "matrix/apfsx.after__noop.raw",
    ] {
        let image = fixture(relative);
        let info = run(&["info", &image]);
        assert!(info.contains("\"container\":"), "{info}");
        let versions = run(&["versions", &image, "/Fixture/binary.bin"]);
        assert!(versions.contains("\"views\":"), "{versions}");
    }
}

#[test]
fn selects_checkpoint_and_reports_volume_flags() {
    for (relative, xid, role, sensitive) in [
        ("matrix/apfs.after__noop.raw", 18, 0, false),
        ("matrix/apfsx.after__noop.raw", 17, 0, true),
        ("tm/base.raw", 134, 384, true),
    ] {
        let image = fixture(relative);
        let result = run(&["info", &image]);
        assert!(result.contains(&format!("\"xid\":{xid},")), "{result}");
        assert!(result.contains(&format!("\"role\":{role},")), "{result}");
        assert!(
            result.contains(&format!("\"case_sensitive\":{sensitive},")),
            "{result}"
        );
        assert!(result.contains("\"encrypted\":false"), "{result}");
    }
}

#[test]
fn directory_lookup_respects_volume_case_policy() {
    let folded = fixture("matrix/apfs.after__noop.raw");
    let sensitive = fixture("matrix/apfsx.after__noop.raw");
    let config = run(&["versions", &folded, "/fIXTURE/BINARY.BIN"]);
    assert!(config.contains("\"physical_blocks\":"), "{config}");
    let exact = run(&["versions", &sensitive, "/Fixture/binary.bin"]);
    assert!(exact.contains("\"physical_blocks\":"), "{exact}");
    let absent = Command::new(env!("CARGO_BIN_EXE_apfs-analyze"))
        .args(["versions", &sensitive, "/fIXTURE/BINARY.BIN", "--json"])
        .output()
        .unwrap();
    assert!(!absent.status.success());
    assert!(String::from_utf8(absent.stdout)
        .unwrap()
        .contains("no match"));
}

#[test]
fn time_machine_versions_include_snapshot_and_live_paths() {
    let image = fixture("tm/base.raw");
    let versions = run(&[
        "versions",
        &image,
        "--suffix",
        "/Data/Users/admin/Data/vm/vm.hds",
    ]);
    assert!(versions.contains("\"view_count\":5,"), "{versions}");
    assert!(versions.contains("\"version_count\":3,"), "{versions}");
    let inodes: Vec<_> = versions
        .match_indices("\"inode\":")
        .map(|(i, rest)| versions[i + rest.len()..].split(',').next().unwrap())
        .collect();
    assert_eq!(inodes, ["3398", "3968", "3968", "5042", "5042"]);
    assert_eq!(versions.matches("\"physical_blocks\":6144").count(), 5);
}

#[test]
fn extentref_inventory_matches_phase0_evidence() {
    for (path, filename, expected) in [
        (
            "tm/base.raw",
            "/Data/Users/admin/Data/vm/vm.hds",
            vec![820, 60, 15, 16, 46],
        ),
        (
            "matrix/apfs.after__noop.raw",
            "/Fixture/binary.bin",
            vec![115, 16, 2],
        ),
    ] {
        let image = fixture(path);
        let flags = if path.starts_with("tm/") {
            vec!["--suffix"]
        } else {
            vec![]
        };
        let mut args = vec!["plan-size", &image];
        args.extend(flags);
        args.push(filename);
        let result = run(&args);
        let counts: Vec<u64> = result
            .match_indices("\"extentref_record_count\":")
            .map(|(i, key)| {
                result[i + key.len()..]
                    .split([',', '}'])
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            })
            .collect();
        assert_eq!(counts, expected);
    }
}

#[test]
fn time_machine_plan_closes_over_live_metadata() {
    let image = fixture("tm/base.raw");
    let plan = run(&[
        "plan-size",
        &image,
        "--suffix",
        "Data/Users/admin/Data/vm/vm.hds",
    ]);
    assert!(plan.contains("\"added_by_sharing_closure\":true"), "{plan}");
    assert!(plan.contains("\"closure_added_view_xids\":[134]"), "{plan}");
    assert!(plan.contains("\"marker_hazards\":["), "{plan}");
    for (oid, xid, deleted_at) in [(1371, 22, 69), (1419, 66, 90), (1460, 87, 117)] {
        assert!(plan.contains(&format!(
            "\"oid\":{oid},\"xid\":{xid},\"neighbor_xid\":{deleted_at},\"action\":\"following_deleted_marker_without_predecessor\""
        )), "{plan}");
    }
    for nodes in [
        "[81129,81461,81462]",
        "[81140,81473,81489]",
        "[81152,81504,81513,81519]",
        "[81120,81266,81464,81472]",
        "[81120,81159,81556]",
    ] {
        assert!(
            plan.contains(&format!("\"nodes_to_rewrite\":{nodes}")),
            "{plan}"
        );
    }
    let (_, reads) = plan.split_once("\"blocks_read\":").unwrap();
    let reads: u64 = reads.split(',').next().unwrap().parse().unwrap();
    assert!(reads < 2000, "{reads} metadata block reads");
    assert!(plan.contains("\"admitted\":true,\"refusals\":[]"), "{plan}");
}

#[test]
fn band_size_changes_projected_band_reclamation() {
    let image = fixture("tm/base.raw");
    let path = "Data/Users/admin/Data/vm/vm.hds";
    let default = run(&["plan-size", &image, "--suffix", path]);
    assert!(
        default.contains("\"band_size_bytes\":67108864"),
        "{default}"
    );
    assert!(default.contains("\"newly_free_bands\":0"), "{default}");
    let blocks = run(&["plan-size", &image, "--suffix", path, "--band-size", "4096"]);
    assert!(blocks.contains("\"band_size_bytes\":4096"), "{blocks}");
    assert!(blocks.contains("\"newly_free_bands\":12288"), "{blocks}");
}

struct Scratch {
    path: std::path::PathBuf,
    file: std::fs::File,
}

impl Scratch {
    fn whole_container(source: &str) -> Self {
        use std::io::{Read, Seek, SeekFrom};
        let parent = Path::new(env!("CARGO_BIN_EXE_apfs-analyze"))
            .parent()
            .unwrap();
        let path = parent.join(format!(
            "analyzer-test-{}-{:?}.raw",
            std::process::id(),
            std::thread::current().id()
        ));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let mut original = std::fs::File::open(source).unwrap();
        original.seek(SeekFrom::Start(20480)).unwrap();
        assert_eq!(
            std::io::copy(&mut original.take(32758 * 4096), &mut file).unwrap(),
            32758 * 4096
        );
        Self { path, file }
    }

    fn name(&self) -> &str {
        self.path.to_str().unwrap()
    }

    fn read(&self, block: u64) -> Vec<u8> {
        use std::os::unix::fs::FileExt;
        let mut bytes = vec![0; 4096];
        self.file.read_exact_at(&mut bytes, block * 4096).unwrap();
        bytes
    }

    fn write(&self, block: u64, bytes: &mut [u8]) {
        use std::os::unix::fs::FileExt;
        let mut sums = [0, 0];
        for word in bytes[8..].chunks_exact(4) {
            sums[0] =
                (sums[0] + u64::from(u32::from_le_bytes(word.try_into().unwrap()))) % 0xffff_ffff;
            sums[1] = (sums[1] + sums[0]) % 0xffff_ffff;
        }
        let low = 0xffff_ffff - (sums[0] + sums[1]) % 0xffff_ffff;
        let high = 0xffff_ffff - (sums[0] + low) % 0xffff_ffff;
        patch(bytes, 0, high << 32 | low);
        self.file.write_all_at(bytes, block * 4096).unwrap();
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_file(&self.path).unwrap();
    }
}

fn patch<const N: usize>(bytes: &mut [u8], offset: usize, value: impl IntoBytes<N>) {
    bytes[offset..offset + N].copy_from_slice(&value.bytes());
}

trait IntoBytes<const N: usize> {
    fn bytes(self) -> [u8; N];
}
impl IntoBytes<4> for u32 {
    fn bytes(self) -> [u8; 4] {
        self.to_le_bytes()
    }
}
impl IntoBytes<8> for u64 {
    fn bytes(self) -> [u8; 8] {
        self.to_le_bytes()
    }
}

fn refusal(image: &str, reason: &str) {
    refused(&["info", image], reason);
}

fn refused(args: &[&str], reason: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_apfs-analyze"))
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.starts_with("{\"refusal\":"), "{json}");
    assert!(json.contains(reason), "{json}");
}

#[test]
fn whole_disk_checkpoint_and_named_refusals() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let scratch = Scratch::whole_container(&image);
    let info = run(&["info", scratch.name()]);
    assert!(
        info.contains("\"xid\":18,\"byte_offset\":0,\"checkpoint_block\":4"),
        "{info}"
    );
    let mut superblock = scratch.read(17148);
    patch(&mut superblock, 264, 0u64);
    scratch.write(17148, &mut superblock);
    refusal(scratch.name(), "APFS_FS_UNENCRYPTED");
    patch(&mut superblock, 264, 1u64);
    patch(&mut superblock, 56, 0x1001u64);
    scratch.write(17148, &mut superblock);
    refusal(
        scratch.name(),
        "unknown APFS incompatible feature, bits 0x1000",
    );
}

#[test]
fn multi_block_space_manager_uses_cab_to_find_bitmap() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let scratch = Scratch::whole_container(&image);
    let baseline = run(&[
        "plan-size",
        scratch.name(),
        "/Fixture/clone.bin",
        "--band-size",
        "4096",
    ]);
    let mut space = scratch.read(75);
    let addresses = u32::from_le_bytes(space[80..84].try_into().unwrap()) as usize;
    let mut cab = vec![0; 4096];
    patch(&mut cab, 8, 32757u64);
    patch(&mut cab, 16, 18u64);
    patch(&mut cab, 24, 0x40000006u32);
    patch(&mut cab, 36, 1u32);
    cab[40..48].copy_from_slice(&space[addresses..addresses + 8]);
    scratch.write(32757, &mut cab);
    space.resize(8192, 0);
    patch(&mut space, 68, 1u32);
    patch(&mut space, 80, 4096u32);
    patch(&mut space, 4096, 32757u64);
    scratch.write(74, &mut space);

    let mut map = scratch.read(3);
    patch(&mut map, 48, 8192u32);
    patch(&mut map, 72, 74u64);
    scratch.write(3, &mut map);
    let mut checkpoint = scratch.read(4);
    patch(&mut checkpoint, 144, 65u32);
    patch(&mut checkpoint, 148, 5u32);
    scratch.write(4, &mut checkpoint);

    let result = run(&[
        "plan-size",
        scratch.name(),
        "/Fixture/clone.bin",
        "--band-size",
        "4096",
    ]);
    for key in [
        "\"newly_free_bands\":4",
        "\"freed_now_bytes\":16384",
        "clone-shared physical blocks",
    ] {
        assert!(baseline.contains(key) && result.contains(key), "{result}");
    }
    assert_ne!(baseline, result);
}

type Row = (Vec<u8>, Vec<u8>);

fn number(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn tree_header(
    address: u64,
    level: u16,
    subtype: u32,
    root: bool,
    fixed: bool,
    count: usize,
) -> Vec<u8> {
    let mut block = vec![0u8; 4096];
    patch(&mut block, 8, address);
    patch(&mut block, 16, 200u64);
    patch(
        &mut block,
        24,
        if root { 0x40000002u32 } else { 0x40000003u32 },
    );
    patch(&mut block, 28, subtype);
    let flags = u16::from(root) | (u16::from(level == 0) << 1) | (u16::from(fixed) << 2);
    block[32..34].copy_from_slice(&flags.to_le_bytes());
    block[34..36].copy_from_slice(&level.to_le_bytes());
    patch(&mut block, 36, count as u32);
    if root {
        patch(&mut block, 4060, 4096u32);
    }
    block
}

fn snapshot_node(scratch: &Scratch, at: u64, level: u16, rows: &[Row]) {
    let root = level != 0;
    let mut block = tree_header(at, level, 16, root, false, rows.len());
    let end = if root { 4056 } else { 4096 };
    let table = 8 * rows.len();
    let mut key_at = 56 + table;
    let mut value_at = end;
    block[42..44].copy_from_slice(&(table as u16).to_le_bytes());
    for (i, (key, value)) in rows.iter().enumerate() {
        value_at -= value.len();
        assert!(key_at + key.len() <= value_at);
        block[key_at..key_at + key.len()].copy_from_slice(key);
        block[value_at..value_at + value.len()].copy_from_slice(value);
        let positions = [key_at - 56 - table, key.len(), end - value_at, value.len()];
        for (at, position) in positions.into_iter().enumerate() {
            let at = 56 + 8 * i + 2 * at;
            block[at..at + 2].copy_from_slice(&(position as u16).to_le_bytes());
        }
        key_at += key.len();
    }
    scratch.write(at, &mut block);
}

fn snapshot_metadata(scratch: &Scratch, live: &[u8]) -> u64 {
    let mut metadata = Vec::new();
    let mut names = Vec::new();
    for xid in 101..=165u64 {
        let mut frozen = live.to_vec();
        let physical = 28000 + xid;
        patch(&mut frozen, 8, physical);
        patch(&mut frozen, 16, xid);
        patch(&mut frozen, 24, 0x4000000du32);
        patch(&mut frozen, 144, 0u64);
        patch(&mut frozen, 152, 0u64);
        scratch.write(physical, &mut frozen);
        let name = format!("snapshot-{xid}\0");
        let mut value = vec![0; 50];
        patch(&mut value, 0, number(live, 144));
        patch(&mut value, 8, physical);
        patch(&mut value, 40, 0x40000002u32);
        value[48..50].copy_from_slice(&(name.len() as u16).to_le_bytes());
        value.extend_from_slice(name.as_bytes());
        metadata.push(((1 << 60 | xid).to_le_bytes().to_vec(), value));

        let mut key = (12u64 << 60).wrapping_sub(1).to_le_bytes().to_vec();
        key.extend_from_slice(&(name.len() as u16).to_le_bytes());
        key.extend_from_slice(name.as_bytes());
        names.push((key, xid.to_le_bytes().to_vec()));
    }
    let mut index = Vec::new();
    for (rows, address) in [
        (&metadata[..33], 29001u64),
        (&metadata[33..], 29002),
        (&names, 29003),
    ] {
        snapshot_node(scratch, address, 0, rows);
        index.push((rows[0].0.clone(), address.to_le_bytes().to_vec()));
    }
    snapshot_node(scratch, 29000, 1, &index);
    29000
}

fn four_level_omap(scratch: &Scratch, header: &mut [u8]) {
    let original = scratch.read(number(header, 48));
    let toc = 56 + u16::from_le_bytes(original[40..42].try_into().unwrap()) as usize;
    let keys = toc + u16::from_le_bytes(original[42..44].try_into().unwrap()) as usize;
    let key_at = keys + u16::from_le_bytes(original[toc..toc + 2].try_into().unwrap()) as usize;
    let first_key = &original[key_at..key_at + 16];
    let records = u32::from_le_bytes(original[36..40].try_into().unwrap()) as usize;
    let mut leaf = original.clone();
    for i in 0..records {
        let offset = toc + 4 * i + 2;
        let back = u16::from_le_bytes(original[offset..offset + 2].try_into().unwrap()) as usize;
        leaf[4096 - back..4112 - back].copy_from_slice(&original[4056 - back..4072 - back]);
    }
    patch(&mut leaf, 8, 29103u64);
    patch(&mut leaf, 24, 0x40000003u32);
    leaf[32] &= !1;
    scratch.write(29103, &mut leaf);
    for level in 1..=3u16 {
        let at = 29103 - u64::from(level);
        let root = level == 3;
        let mut node = tree_header(at, level, 11, root, true, 1);
        node[42..44].copy_from_slice(&4u16.to_le_bytes());
        node[58..60].copy_from_slice(&8u16.to_le_bytes());
        node[60..76].copy_from_slice(first_key);
        patch(&mut node, if root { 4048 } else { 4088 }, at + 1);
        scratch.write(at, &mut node);
    }
    patch(header, 36, 65u32);
    patch(header, 44, 0x40000002u32);
    patch(header, 48, 29100u64);
    patch(header, 56, omap_snapshots(scratch, 101..=165));
}

fn omap_snapshots(scratch: &Scratch, xids: std::ops::RangeInclusive<u64>) -> u64 {
    let count = xids.clone().count();
    let mut node = tree_header(29200, 0, 19, true, true, count);
    node[42..44].copy_from_slice(&(4 * count as u16).to_le_bytes());
    let keys = 56 + 4 * count;
    for (i, xid) in xids.enumerate() {
        patch(&mut node, keys + 8 * i, xid);
        let toc = 56 + 4 * i;
        node[toc..toc + 2].copy_from_slice(&(8 * i as u16).to_le_bytes());
        node[toc + 2..toc + 4].copy_from_slice(&(16 * (i as u16 + 1)).to_le_bytes());
    }
    scratch.write(29200, &mut node);
    29200
}

#[test]
fn traverses_65_snapshots_through_a_four_level_omap() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let scratch = Scratch::whole_container(&image);
    for address in [3, 4, 75, 76, 77, 78] {
        let mut block = scratch.read(address);
        patch(&mut block, 16, 200u64);
        scratch.write(address, &mut block);
    }
    let mut live = scratch.read(17148);
    let root = snapshot_metadata(&scratch, &live);
    patch(&mut live, 152, root);
    patch(&mut live, 216, 65u64);
    let address = number(&live, 128);
    let mut omap = scratch.read(address);
    four_level_omap(&scratch, &mut omap);
    scratch.write(address, &mut omap);
    scratch.write(17148, &mut live);

    let result = run(&["versions", scratch.name(), "/Fixture/binary.bin"]);
    assert!(
        result.contains("\"view_count\":66,\"version_count\":1,"),
        "{result}"
    );
    assert_eq!(result.matches("\"physical_blocks\":33").count(), 66);

    omap_snapshots(&scratch, 102..=166);
    let versions = ["versions", scratch.name(), "/Fixture/binary.bin"];
    refused(&versions, "omap snapshots disagree");
    omap_snapshots(&scratch, 101..=165);
    let mut parent = scratch.read(29102);
    let leaf_xid = number(&scratch.read(29103), 16);
    patch(&mut parent, 16, leaf_xid - 1);
    scratch.write(29102, &mut parent);
    refused(&versions, "omap node identity or level");
}

#[test]
fn plan_names_inode_refusals() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let scratch = Scratch::whole_container(&image);
    for (address, at) in [(17023, 2539), (17112, 2712), (17142, 2712)] {
        let mut block = scratch.read(address);
        let internal = number(&block, at + 48);
        let bsd = u32::from_le_bytes(block[at + 68..at + 72].try_into().unwrap());
        patch(&mut block, at + 48, internal | 0x400002);
        patch(&mut block, at + 56, 2u32);
        patch(&mut block, at + 68, bsd | 0x20);
        scratch.write(address, &mut block);
    }
    let plan = run(&["plan-size", scratch.name(), "/Fixture/binary.bin"]);
    for reason in [
        "hard link",
        "DIR_STATS target inode",
        "compressed inode",
        "snapshot COW-exempt inode",
    ] {
        assert!(plan.contains(&format!("inode 23): {reason}")), "{plan}");
    }
    assert!(plan.contains("\"admitted\":false"), "{plan}");
}

fn extentref_roots(scratch: &Scratch) -> Vec<u64> {
    (0..32758u64)
        .filter(|block| {
            let data = scratch.read(*block);
            data[24..28] == 0x40000002u32.to_le_bytes() && data[28..32] == 15u32.to_le_bytes()
        })
        .collect()
}

#[test]
fn snapshot_extentref_tree_may_be_newer_than_its_snapshot() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let path = "/Fixture/binary.bin";
    for (xid, accepted) in [(18u64, true), (19, false)] {
        let scratch = Scratch::whole_container(&image);
        let before = run(&["plan-size", scratch.name(), path]);
        let live_root = number(&scratch.read(17148), 144);
        let roots = extentref_roots(&scratch);
        assert!(roots.contains(&live_root) && roots.len() > 1, "{roots:?}");
        for root in roots.into_iter().filter(|root| *root != live_root) {
            let mut block = scratch.read(root);
            patch(&mut block, 16, xid);
            scratch.write(root, &mut block);
        }
        if accepted {
            assert_eq!(run(&["plan-size", scratch.name(), path]), before);
            continue;
        }
        let output = Command::new(env!("CARGO_BIN_EXE_apfs-analyze"))
            .args(["plan-size", scratch.name(), path, "--json"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("extentrefs for view"));
    }
}

#[test]
fn alternative_paths_merge_and_refuse_ambiguity() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let views = |paths: &[&str]| {
        let result = run(&[&["versions", image.as_str()], paths].concat());
        let start = result.find("\"view_count\"").unwrap();
        let end = result.find("\"blocks_read\"").unwrap();
        result[start..end].to_string()
    };
    let plain = views(&["/Fixture/binary.bin"]);
    assert_eq!(
        views(&["/Missing/binary.bin", "/Fixture/binary.bin"]),
        plain
    );
    assert_eq!(
        views(&["/Fixture/binary.bin", "/Missing/binary.bin"]),
        plain
    );
    let versions = ["versions", image.as_str()];
    for (paths, reason) in [
        (
            vec!["/Fixture/binary.bin"; 2],
            "more than one alternative path",
        ),
        (vec!["/Missing::/Fixture/binary.bin"], "no match"),
        (
            vec!["/Fixture/binary.bin", "Fixture/x"],
            "expected a file path",
        ),
        (vec![], "expected at least one PATH"),
        (
            vec!["/Fixture/binary.bin", "--image-offset", "0"],
            "on plan-size",
        ),
        (
            vec!["--sufix", "/Fixture/binary.bin"],
            "unknown flag --sufix",
        ),
    ] {
        refused(&[&versions, paths.as_slice()].concat(), reason);
    }
}

#[test]
fn bad_options_are_refused_before_the_image_opens() {
    for (args, reason) in [
        (
            vec!["--band-size", "4096", "--band-size", "8192"],
            "--band-size is given more than once",
        ),
        (
            vec!["--image-offset", "0", "--image-offset", "4096"],
            "--image-offset is given more than once",
        ),
        (
            vec!["--suffix", "--suffix"],
            "--suffix is given more than once",
        ),
        (vec!["--json"], "--json is given more than once"),
        (vec!["--bogus"], "unknown flag --bogus"),
        (vec!["--band-size"], "requires a byte count"),
        (vec!["--band-size", "0"], "band size must be"),
        (vec!["--band-size", "4097"], "band size must be"),
        (vec!["--image-offset", "512"], "--image-offset must be"),
        (vec!["/a/../b"], "expected a file path"),
    ] {
        let start = ["plan-size", "/nonexistent.raw", "/x"];
        refused(&[&start, args.as_slice()].concat(), reason);
    }
}

#[test]
fn damaged_tree_node_on_the_path_is_refused() {
    use std::os::unix::fs::FileExt;
    let image = fixture("matrix/apfs.after__noop.raw");
    for subtype in [14u32, 15, 11, 16, 19] {
        let scratch = Scratch::whole_container(&image);
        let mut damaged = 0;
        for block in 0..32758u64 {
            let mut data = scratch.read(block);
            let kind = u32::from_le_bytes(data[24..28].try_into().unwrap()) & 0xffff;
            if !(2..=3).contains(&kind) || data[28..32] != subtype.to_le_bytes() {
                continue;
            }
            data[2000] ^= 1;
            scratch.file.write_all_at(&data, block * 4096).unwrap();
            damaged += 1;
        }
        assert!(damaged > 0, "subtype {subtype}");
        refused(
            &["plan-size", scratch.name(), "/Fixture/binary.bin"],
            "Fletcher-64 checksum mismatch",
        );
    }
}

#[test]
fn plan_names_the_checkpoint_it_read() {
    use std::os::unix::fs::FileExt;
    let scratch = Scratch::whole_container(&fixture("matrix/apfs.after__noop.raw"));
    let args = ["plan-size", scratch.name(), "/Fixture/generation.txt"];
    assert!(run(&args).contains("\"container\":{\"xid\":18,"));
    let intact = run(&args);
    assert!(
        intact.contains("\"admitted\":true,\"refusals\":[]"),
        "{intact}"
    );
    assert!(
        intact.contains("\"newer_checkpoint_blocks\":[]"),
        "{intact}"
    );
    let (map, superblock) = (scratch.read(3), scratch.read(4));
    let flipped = |block: &[u8]| {
        let mut data = block.to_vec();
        data[2000] ^= 1;
        data
    };
    for (name, at, damage, evidence) in [
        (
            "superblock checksum",
            4,
            flipped(&superblock),
            "{\"block\":4,\"xid\":18,\"reason\":\"Fletcher-64 checksum mismatch at block 0x4\"}",
        ),
        (
            "superblock erased",
            4,
            vec![0; 4096],
            "{\"block\":3,\"xid\":18,\"reason\":\"no usable superblock for this checkpoint\"}",
        ),
        (
            "map checksum",
            3,
            flipped(&map),
            "{\"block\":4,\"xid\":18,\"reason\":\"checkpoint xid 18: Fletcher-64 checksum mismatch at block 0x3\"}",
        ),
    ] {
        scratch.file.write_all_at(&damage, at * 4096).unwrap();
        let plan = run(&args);
        assert!(plan.contains("\"container\":{\"xid\":17,"), "{name}: {plan}");
        assert!(plan.contains(evidence), "{name}: {plan}");
        assert!(plan.contains("\"admitted\":false"), "{name}: {plan}");
        assert!(
            plan.contains("newer checkpoint xid 18 was not usable"),
            "{name}: {plan}"
        );
        scratch.file.write_all_at(&map, 3 * 4096).unwrap();
        scratch.file.write_all_at(&superblock, 4 * 4096).unwrap();
    }
    assert_eq!(run(&args), intact);
    let current = scratch.read(0);
    let mut stale = current.clone();
    patch(&mut stale, 16, 17u64);
    scratch.write(0, &mut stale);
    assert_eq!(run(&args), intact);
    scratch.file.write_all_at(&[0; 8192], 3 * 4096).unwrap();
    let plan = run(&args);
    assert!(plan.contains("\"container\":{\"xid\":17,"), "{plan}");
    assert!(
        plan.contains("\"xid\":18,\"reason\":\"checkpoint data without a usable superblock\""),
        "{plan}"
    );
    assert!(plan.contains("\"admitted\":false"), "{plan}");
    scratch.file.write_all_at(&map, 3 * 4096).unwrap();
    scratch.file.write_all_at(&superblock, 4 * 4096).unwrap();
    scratch.file.write_all_at(&current, 0).unwrap();
    let ring_start = u64::from_le_bytes(superblock[120..128].try_into().unwrap());
    let ring_blocks = u32::from_le_bytes(superblock[108..112].try_into().unwrap());
    let last = ring_start + u64::from(ring_blocks) - 1;
    let mut leftover = vec![0; 4096];
    patch(&mut leftover, 16, 19u64);
    leftover[24..28].copy_from_slice(&0x80000011u32.to_le_bytes());
    scratch.file.write_all_at(&leftover, last * 4096).unwrap();
    assert_eq!(run(&args), intact);
    scratch.write(last, &mut leftover);
    assert!(run(&args).contains("newer checkpoint xid 19 was not usable"));
    scratch.file.write_all_at(&[0; 4096], last * 4096).unwrap();
    let mut locator = scratch.read(0);
    patch(&mut locator, 16, 19u64);
    scratch.write(0, &mut locator);
    let plan = run(&args);
    assert!(
        plan.contains(
            "{\"block\":0,\"xid\":19,\"reason\":\"no usable superblock for this checkpoint\"}"
        ),
        "{plan}"
    );
    assert!(plan.contains("\"admitted\":false"), "{plan}");
}

#[test]
fn a_truncated_container_is_named_as_such() {
    let scratch = Scratch::whole_container(&fixture("matrix/apfs.after__noop.raw"));
    scratch.file.set_len(32757 * 4096).unwrap();
    refused(
        &["info", scratch.name()],
        "image holds 32757 of the container's 32758 blocks",
    );
}

#[test]
fn versions_name_why_a_directory_is_not_a_target() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let result = run(&["versions", &image, "/Fixture"]);
    assert!(
        result.contains("\"refusals\":[\"target is not a regular file\"]"),
        "{result}"
    );
}

#[test]
fn image_offset_moves_band_boundaries() {
    let image = fixture("tm/base.raw");
    let bands = |offset: &str| {
        let result = run(&[
            "plan-size",
            &image,
            "--suffix",
            "Data/Users/admin/Data/vm/vm.hds",
            "--band-size",
            "5242880",
            "--image-offset",
            offset,
        ]);
        let start = result.find("\"bands\":").unwrap();
        result[start..start + 160].to_string()
    };
    assert_eq!(bands("0"), bands("5242880"));
    assert_ne!(bands("0"), bands("2097152"));
}

#[test]
fn character_devices_without_a_container_are_refused() {
    for (device, reason) in [
        ("/dev/null", "image ends inside a header"),
        ("/dev/zero", "no valid APFS NXSB"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_apfs-analyze"))
            .args(["info", device, "--json"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{device}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(reason),
            "{device}"
        );
    }
}

#[test]
fn freed_block_already_free_in_bitmap_is_refused() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let scratch = Scratch::whole_container(&image);
    let args = [
        "plan-size",
        scratch.name(),
        "/Fixture/clone.bin",
        "--band-size",
        "4096",
    ];
    let plan = run(&args);
    let (_, rest) = plan.split_once("\"physical_block\":").unwrap();
    let block: usize = rest.split(',').next().unwrap().parse().unwrap();

    let space = scratch.read(75);
    let addresses = u32::from_le_bytes(space[80..84].try_into().unwrap()) as usize;
    let cib_at = number(&space, addresses);
    let mut cib = scratch.read(cib_at);
    let free = u32::from_le_bytes(cib[60..64].try_into().unwrap());
    patch(&mut cib, 60, free + 1);
    let bitmap_at = number(&cib, 64);
    let mut bitmap = scratch.read(bitmap_at);
    assert_ne!(bitmap[block / 8] & (1 << (block % 8)), 0);
    bitmap[block / 8] &= !(1 << (block % 8));
    scratch.write(cib_at, &mut cib);
    use std::os::unix::fs::FileExt;
    scratch
        .file
        .write_all_at(&bitmap, bitmap_at * 4096)
        .unwrap();
    refused(&args, "referenced file block is free");
}

#[test]
fn two_apfs_partitions_are_refused() {
    let image = fixture("matrix/apfs.after__noop.raw");
    let copy = format!("{}.two", Scratch::whole_container(&image).name());
    let mut bytes = std::fs::read(&image).unwrap();
    assert_eq!(&bytes[512..520], b"EFI PART");
    let table = number(&bytes, 512 + 72) as usize * 512;
    let first = bytes[table..table + 128].to_vec();
    bytes[table + 128..table + 256].copy_from_slice(&first);
    std::fs::write(&copy, bytes).unwrap();
    refusal(&copy, "more than one APFS partition");
    std::fs::remove_file(copy).unwrap();
}
