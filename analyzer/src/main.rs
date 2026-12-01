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

use container::{Container, NewerBlock, Volume};
use disk::*;
use json::{array, nullable, object, quote};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let flag = args.iter().position(|arg| arg == "--json");
    let json = flag.map(|at| args.remove(at)).is_some();
    let repeated = args.iter().any(|arg| arg == "--json");
    let result = if repeated {
        Err(format!("--json {DUPLICATE}"))
    } else {
        run(&args)
    };
    match result {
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
            let plan = cmd == "plan-size";
            let options = Options::parse(rest, plan)?;
            versions(Container::open(image)?, &options, plan)
        }
        _ => Err(
            "usage: apfs-analyze info IMAGE | versions IMAGE [--suffix] PATH... | plan-size IMAGE [--suffix] [--band-size BYTES] [--image-offset BYTES] PATH... [--json]"
                .into(),
        ),
    }
}

struct Options {
    paths: Vec<String>,
    suffix: bool,
    band_size: u64,
    image_offset: Option<u64>,
}

const DUPLICATE: &str = "is given more than once";

impl Options {
    fn parse(args: &[String], plan: bool) -> Result<Self> {
        let mut options = Self {
            paths: Vec::new(),
            suffix: false,
            band_size: space::DEFAULT_BAND_SIZE,
            image_offset: None,
        };
        let mut seen = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if arg.starts_with("--") {
                require(!seen.contains(&arg), &format!("{arg} {DUPLICATE}"))?;
                seen.push(arg);
            }
            match arg.as_str() {
                "--suffix" => options.suffix = true,
                "--band-size" => options.band_size = byte_count(arg, args.next(), plan)?,
                "--image-offset" => {
                    options.image_offset = Some(byte_count(arg, args.next(), plan)?)
                }
                flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
                _ => options.paths.push(arg.clone()),
            }
        }
        options.validate()?;
        Ok(options)
    }

    fn validate(&self) -> Result<()> {
        require(!self.paths.is_empty(), "expected at least one PATH")?;
        require(
            self.band_size > 0 && self.band_size.is_multiple_of(BLOCK),
            "band size must be a positive multiple of 4096 bytes",
        )?;
        let origin = self.image_offset.unwrap_or(0);
        require(
            origin < 1 << 60 && origin.is_multiple_of(BLOCK),
            "--image-offset must be a multiple of 4096 bytes below 2^60",
        )?;
        self.parts().map(|_| ())
    }

    fn parts(&self) -> Result<Vec<Vec<&str>>> {
        self.paths
            .iter()
            .map(|path| {
                let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
                require(
                    (self.suffix || path.starts_with('/'))
                        && parts.iter().all(|part| {
                            !part.is_empty()
                                && *part != "."
                                && *part != ".."
                                && !part.contains('\0')
                        }),
                    "expected a file path without empty, dot, or dot-dot components",
                )?;
                Ok(parts)
            })
            .collect()
    }
}

fn byte_count(flag: &str, value: Option<&String>, plan: bool) -> Result<u64> {
    value
        .filter(|_| plan)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("{flag} requires a byte count on plan-size"))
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

fn container_info(c: &Container) -> String {
    object([
        ("xid", u64le(&c.nx, 16).to_string()),
        ("byte_offset", c.disk.offset.to_string()),
        ("checkpoint_block", c.checkpoint.0.to_string()),
        ("block_size", BLOCK.to_string()),
        ("block_count", c.disk.blocks.to_string()),
        ("incompatible_features", u64le(&c.nx, 64).to_string()),
        (
            "newer_checkpoint_blocks",
            array(c.newer.iter().map(newer_block_info)),
        ),
    ])
}

fn newer_block_info(newer: &NewerBlock) -> String {
    object([
        ("block", newer.block.0.to_string()),
        ("xid", newer.xid.0.to_string()),
        ("reason", quote(&newer.reason)),
    ])
}

fn checkpoint_refusal(c: &Container) -> Option<String> {
    let newest = c.newer.iter().map(|newer| newer.xid).max()?;
    Some(format!(
        "newer checkpoint xid {} was not usable; read xid {}",
        newest.0,
        u64le(&c.nx, 16)
    ))
}

fn info(mut c: Container) -> Result<String> {
    let container = container_info(&c);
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

fn versions(mut c: Container, options: &Options, plan: bool) -> Result<String> {
    let paths = options.parts()?;
    require(
        !plan || !c.disk.device || options.image_offset.is_some(),
        "a device needs --image-offset: its byte offset from the start of the disk image",
    )?;
    let origin = options.image_offset.unwrap_or(0);
    let container = container_info(&c);
    require(
        c.volumes.len() == 1,
        "path lookup requires one volume in the container",
    )?;
    let views = snapshot::views(&mut c.disk, c.volumes.pop().unwrap())?;
    let mut files = Vec::new();
    for view in &views {
        files.push(
            find_any(&mut c.disk, view, &paths, options.suffix, plan).map_err(|error| {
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
        .transpose()?
        .map(|mut plan| {
            plan.refusals.extend(checkpoint_refusal(&c));
            plan
        });
    let bands = refs
        .as_ref()
        .map(|refs| {
            space::bands(
                &mut c.disk,
                &c.space,
                options.band_size,
                origin,
                &refs.freed,
            )
        })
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
        ("container", container),
        ("paths", array(options.paths.iter().map(|path| quote(path)))),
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
        ("bands_partly_outside", bands.outside.to_string()),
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
        (
            "refusals",
            array(file.refusals.iter().map(|reason| quote(reason))),
        ),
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
