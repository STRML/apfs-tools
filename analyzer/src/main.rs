#![forbid(unsafe_code)]
mod container;
mod disk;
mod extentref;
mod fs;
mod json;
mod names;
mod plan;
mod snapshot;
mod space;
mod tree;

use container::{Container, Volume};
use disk::*;
use json::{array, nullable, object, quote};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|arg| arg == "--json");
    args.retain(|arg| arg != "--json");
    match run(&args) {
        Ok(result) if json => println!("{result}"),
        Ok(result) => println!("{}", json::pretty(&result)),
        Err(error) => {
            if json {
                println!("{}", object([("refusal", quote(&error))]));
            }
            eprintln!("{error}");
            std::process::exit(2);
        }
    }
}

fn run(args: &[String]) -> Result<String> {
    match args {
        [cmd, image] if cmd == "info" => info(Container::open(image)?),
        [cmd, image, rest @ ..] if cmd == "versions" || cmd == "plan-size" => {
            let mut rest = rest.to_vec();
            let plan = cmd == "plan-size";
            let mut band_size = space::DEFAULT_BAND_SIZE;
            if let Some(index) = rest.iter().position(|arg| arg == "--band-size") {
                require(
                    plan && index + 1 < rest.len(),
                    "--band-size requires a byte count on plan-size",
                )?;
                band_size = rest[index + 1]
                    .parse()
                    .map_err(|_| "invalid band size in bytes")?;
                rest.drain(index..index + 2);
            }
            let (path, suffix) = match rest.as_slice() {
                [path] => (path, false),
                [flag, path] if flag == "--suffix" => (path, true),
                [path, flag] if flag == "--suffix" => (path, true),
                _ => return Err("expected PATH or --suffix PATH".into()),
            };
            versions(
                Container::open(image)?,
                path,
                suffix,
                plan.then_some(band_size),
            )
        }
        _ => Err(
            "usage: apfs-analyze info IMAGE | (versions|plan-size) IMAGE [--suffix] PATH [--json]"
                .into(),
        ),
    }
}

fn volume_info(v: &Volume) -> String {
    object([
        ("name", quote(&v.name)),
        ("oid", u64le(&v.data, 8).to_string()),
        ("role", u16le(&v.data, 964).to_string()),
        ("case_sensitive", (v.features() & 1 == 0).to_string()),
        ("encrypted", "false".into()),
        ("fs_flags", u64le(&v.data, 264).to_string()),
        ("compatible_features", u64le(&v.data, 40).to_string()),
        (
            "read_only_compatible_features",
            u64le(&v.data, 48).to_string(),
        ),
        ("incompatible_features", v.features().to_string()),
        ("snapshot_count", u64le(&v.data, 216).to_string()),
    ])
}

fn info(mut c: Container) -> Result<String> {
    let container = object([
        ("xid", u64le(&c.nx, 16).to_string()),
        ("byte_offset", c.disk.offset.to_string()),
        ("checkpoint_block", c.checkpoint.0.to_string()),
        ("block_size", BLOCK.to_string()),
        ("block_count", c.disk.blocks.to_string()),
        ("incompatible_features", u64le(&c.nx, 64).to_string()),
    ]);
    let mut volumes = Vec::new();
    for volume in c.volumes {
        let description = volume_info(&volume);
        let views = snapshot::views(&mut c.disk, volume)?;
        volumes.push(object([
            ("volume", description),
            (
                "snapshots",
                array(views.iter().filter(|v| !v.live).map(view_info)),
            ),
        ]));
    }
    Ok(object([
        ("container", container),
        ("volumes", array(volumes)),
    ]))
}

fn find_any(
    disk: &mut disk::Disk,
    view: &fs::View,
    paths: &[Vec<&str>],
    suffix: bool,
    plan: bool,
) -> Result<Option<fs::FileVersion>> {
    let mut found = None;
    for parts in paths {
        let Some(file) = fs::find(disk, view, parts, suffix, plan)? else {
            continue;
        };
        require(found.is_none(), "more than one alternative path exists")?;
        found = Some(file);
    }
    Ok(found)
}

fn versions(mut c: Container, path: &str, suffix: bool, band_size: Option<u64>) -> Result<String> {
    let plan = band_size.is_some();
    let paths: Vec<Vec<&str>> = path
        .split("::")
        .map(|path| path.trim_start_matches('/').split('/').collect())
        .collect();
    require(
        (suffix || path.starts_with('/'))
            && paths.iter().flatten().all(|part| {
                !part.is_empty() && *part != "." && *part != ".." && !part.contains('\0')
            }),
        "expected a file path without empty, dot, or dot-dot components",
    )?;
    require(
        c.volumes.len() == 1,
        "path lookup requires one volume in the container",
    )?;
    let views = snapshot::views(&mut c.disk, c.volumes.pop().unwrap())?;
    let mut files = Vec::new();
    for view in &views {
        files.push(
            find_any(&mut c.disk, view, &paths, suffix, plan).map_err(|error| {
                format!("view {} (xid {}): {error}", view.name, view.volume.xid.0)
            })?,
        );
    }
    let (versions, membership) = versions_of(&files)?;
    let refs = plan
        .then(|| extentref::analyze(&mut c.disk, &views, &files))
        .transpose()?;
    let estimate = refs
        .as_ref()
        .map(|refs| plan::analyze(&mut c.disk, &views, &files, refs))
        .transpose()?;
    let bands = band_size
        .zip(refs.as_ref())
        .map(|(size, refs)| space::bands(&mut c.disk, &c.space, size, &refs.freed))
        .transpose()?;
    let rows = views.iter().zip(&files).zip(&membership).enumerate().map(
        |(i, ((view, file), version))| {
            view_row(
                view,
                file.as_ref(),
                *version,
                estimate.as_ref().map(|plan| &plan.views[i]),
                refs.as_ref().map(|refs| &refs.views[i]),
            )
        },
    );
    let groups = (1..=versions.len()).map(|id| {
        object([
            ("version", id.to_string()),
            (
                "view_xids",
                array(
                    views
                        .iter()
                        .zip(&membership)
                        .filter(|(_, version)| **version == Some(id))
                        .map(|(view, _)| view.volume.xid.0.to_string()),
                ),
            ),
        ])
    });
    Ok(object([
        ("path", quote(path)),
        ("view_count", views.len().to_string()),
        ("version_count", versions.len().to_string()),
        ("versions", array(groups)),
        (
            "freed_now_bytes",
            nullable(refs.as_ref(), |r| bytes(&r.freed)),
        ),
        (
            "held_by_live_bytes",
            nullable(refs.as_ref(), |r| bytes(&r.live_held)),
        ),
        (
            "live_only_bytes",
            nullable(refs.as_ref(), |r| bytes(&r.live_only)),
        ),
        ("views", array(rows)),
        ("blocks_read", c.disk.reads.to_string()),
        ("locator_bytes_read", c.disk.locator_bytes.to_string()),
        ("bands", nullable(bands.as_ref(), band_info)),
        (
            "admitted",
            nullable(estimate.as_ref(), |p| p.refusals.is_empty().to_string()),
        ),
        (
            "refusals",
            nullable(estimate.as_ref(), |p| {
                array(p.refusals.iter().map(|s| quote(s)))
            }),
        ),
        (
            "marker_hazards",
            nullable(estimate.as_ref(), |p| {
                array(p.markers.iter().map(marker_info))
            }),
        ),
        (
            "closure_added_view_xids",
            nullable(estimate.as_ref(), |p| added_views(&views, p)),
        ),
    ]))
}

fn bytes(ranges: &[extentref::Blocks]) -> String {
    (extentref::block_count(ranges) * BLOCK).to_string()
}

fn view_row(
    view: &fs::View,
    file: Option<&fs::FileVersion>,
    version: Option<usize>,
    plan: Option<&plan::ViewPlan>,
    refs: Option<&extentref::ViewReferences>,
) -> String {
    object([
        ("view", view_info(view)),
        ("version", nullable(version.as_ref(), usize::to_string)),
        ("file", nullable(file, file_info)),
        ("plan", nullable(plan, node_info)),
        (
            "extentref_record_count",
            nullable(refs, |r| r.record_count.to_string()),
        ),
        ("blocks_by_refcount", nullable(refs, by_refcount)),
    ])
}

fn by_refcount(refs: &extentref::ViewReferences) -> String {
    array(refs.by_refcount.iter().map(|(count, blocks)| {
        object([
            ("refcount", count.to_string()),
            ("blocks", blocks.to_string()),
        ])
    }))
}

fn added_views(views: &[fs::View], plan: &plan::Plan) -> String {
    array(
        views
            .iter()
            .zip(&plan.views)
            .filter(|(_, row)| row.added())
            .map(|(view, _)| view.volume.xid.0.to_string()),
    )
}

fn node_info(row: &plan::ViewPlan) -> String {
    object([
        (
            "node_count",
            (row.nodes.len() - row.removed.len() + row.new_nodes).to_string(),
        ),
        (
            "nodes_to_rewrite",
            array(row.nodes.difference(&row.removed).map(|n| n.0.to_string())),
        ),
        (
            "nodes_removed",
            array(row.removed.iter().map(|n| n.0.to_string())),
        ),
        (
            "closure_nodes",
            array(row.closure_nodes.iter().map(|n| n.0.to_string())),
        ),
        ("added_by_sharing_closure", row.added().to_string()),
        ("additional_nodes_from_splits", row.new_nodes.to_string()),
    ])
}

fn marker_info(marker: &plan::Marker) -> String {
    object([
        ("oid", marker.oid.0.to_string()),
        ("xid", marker.xid.0.to_string()),
        ("neighbor_xid", marker.neighbor_xid.0.to_string()),
        ("action", quote(marker.action)),
    ])
}

fn band_info(bands: &space::Bands) -> String {
    object([
        ("band_size_bytes", bands.size.to_string()),
        ("candidate_bands", bands.candidates.to_string()),
        (
            "fully_free_candidate_bands_after_removal",
            bands.free_after.to_string(),
        ),
        ("newly_free_bands", bands.newly_free.to_string()),
    ])
}

fn versions_of(
    files: &[Option<fs::FileVersion>],
) -> Result<(Vec<&fs::FileVersion>, Vec<Option<usize>>)> {
    let mut versions: Vec<&fs::FileVersion> = Vec::new();
    let mut membership = Vec::new();
    for file in files {
        membership.push(file.as_ref().map(|file| {
            if let Some(index) = versions.iter().position(|other| file.same(other)) {
                return index + 1;
            }
            versions.push(file);
            versions.len()
        }));
    }
    require(!versions.is_empty(), "no match in any view")?;
    Ok((versions, membership))
}

fn view_info(view: &fs::View) -> String {
    object([
        ("name", quote(&view.name)),
        ("xid", view.volume.xid.0.to_string()),
        ("live", view.live.to_string()),
    ])
}

fn file_info(file: &fs::FileVersion) -> String {
    object([
        ("inode", file.inode.to_string()),
        ("private_id", file.private.to_string()),
        ("size", file.size.to_string()),
        ("mtime_ns", file.mtime.to_string()),
        ("extent_count", file.extents.len().to_string()),
        ("physical_blocks", file.blocks().to_string()),
        (
            "extents",
            array(file.extents.iter().map(|extent| {
                object([
                    ("logical_offset", extent.logical.to_string()),
                    (
                        "physical_block",
                        if extent.paddr.0 != 0 {
                            extent.paddr.0.to_string()
                        } else {
                            "null".into()
                        },
                    ),
                    ("byte_length", extent.length.to_string()),
                ])
            })),
        ),
    ])
}
