#![forbid(unsafe_code)]

use apfs_tools::container::Container;
use apfs_tools::disk::{require, u32le, u64le, Result, BLOCK};
use apfs_tools::json::{array, nullable, object, pretty, quote};
use apfs_tools::snapshot::hex;
use apfs_tools::space;
use apfs_tools::writer::{commit_prune, plan_prune, undo_prune, PruneOptions};

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = if let Some(pos) = args.iter().position(|a| a == "--json") {
        args.remove(pos);
        true
    } else {
        false
    };
    match run(&args) {
        Ok(out) => {
            if json {
                println!("{out}");
            } else {
                println!("{}", pretty(&out));
            }
        }
        Err(err) => {
            if json {
                println!("{}", object([("error", quote(&err))]));
            }
            eprintln!("error: {err}");
            std::process::exit(2);
        }
    }
}

fn usage() -> String {
    "usage:\n  apfs-prune info IMAGE [--json]\n  apfs-prune plan IMAGE [--suffix] [--recursive] [--snapshots-only] [--band-size BYTES] [--image-offset BYTES] PATH... [--json]\n  apfs-prune commit IMAGE [--suffix] [--recursive] [--snapshots-only] --plan DIGEST --commit [--journal PATH] PATH... [--json]\n  apfs-prune undo IMAGE --journal PATH --commit [--json]".into()
}

fn run(args: &[String]) -> Result<String> {
    match args {
        [cmd, image] if cmd == "info" => cmd_info(image),
        [cmd, image, rest @ ..] if cmd == "plan" => cmd_plan(image, rest),
        [cmd, image, rest @ ..] if cmd == "commit" => cmd_commit(image, rest),
        [cmd, image, rest @ ..] if cmd == "undo" => cmd_undo(image, rest),
        _ => Err(usage()),
    }
}

fn cmd_info(image: &str) -> Result<String> {
    let c = Container::open(image)?;
    let vols: Vec<String> = c
        .volumes
        .iter()
        .map(|v| {
            object([
                ("name", quote(&v.name)),
                ("role", (u32le(&v.data, 964) & 0xffff).to_string()),
                ("snapshots", u64le(&v.data, 216).to_string()),
                ("files", u64le(&v.data, 184).to_string()),
                ("directories", u64le(&v.data, 192).to_string()),
                ("alloc_blocks", u64le(&v.data, 88).to_string()),
            ])
        })
        .collect();
    Ok(object([
        ("xid", u64le(&c.nx, 16).to_string()),
        ("checkpoint_block", c.checkpoint.0.to_string()),
        ("blocks", c.disk.blocks.to_string()),
        ("uuid", quote(&hex(&c.nx[72..88]))),
        ("volumes", array(vols)),
        ("newer_checkpoint_blocks", c.newer.len().to_string()),
    ]))
}

struct ParsedArgs {
    opts: PruneOptions,
    plan_digest: Option<String>,
    commit_flag: bool,
    journal: Option<String>,
}

fn parse_flags(rest: &[String], allow_write: bool) -> Result<ParsedArgs> {
    let mut opts = PruneOptions {
        paths: Vec::new(),
        suffix: false,
        recursive: false,
        include_live: true,
        band_size: space::DEFAULT_BAND_SIZE,
        image_offset: None,
    };
    let mut plan_digest = None;
    let mut commit_flag = false;
    let mut journal = None;

    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--suffix" => opts.suffix = true,
            "--recursive" | "-r" => opts.recursive = true,
            "--snapshots-only" => opts.include_live = false,
            "--band-size" => {
                let v: u64 = it
                    .next()
                    .ok_or("missing value for --band-size")?
                    .parse()
                    .map_err(|_| "invalid --band-size")?;
                require(v > 0 && v % BLOCK == 0, "--band-size must be positive multiple of 4096")?;
                opts.band_size = v;
            }
            "--image-offset" => {
                let v: u64 = it
                    .next()
                    .ok_or("missing value for --image-offset")?
                    .parse()
                    .map_err(|_| "invalid --image-offset")?;
                require(v % BLOCK == 0, "--image-offset must be multiple of 4096")?;
                opts.image_offset = Some(v);
            }
            "--plan" if allow_write => {
                plan_digest = Some(it.next().ok_or("missing DIGEST for --plan")?.clone());
            }
            "--commit" if allow_write => commit_flag = true,
            "--journal" if allow_write => {
                journal = Some(it.next().ok_or("missing PATH for --journal")?.clone());
            }
            flag if flag.starts_with('-') => return Err(format!("unknown flag {flag}")),
            _ => opts.paths.push(arg.clone()),
        }
    }
    Ok(ParsedArgs {
        opts,
        plan_digest,
        commit_flag,
        journal,
    })
}

fn cmd_plan(image: &str, rest: &[String]) -> Result<String> {
    let parsed = parse_flags(rest, false)?;
    let plan = plan_prune(image, &parsed.opts)?;
    let views_json: Vec<String> = plan
        .views
        .iter()
        .map(|v| {
            object([
                ("name", quote(&v.name)),
                ("xid", v.xid.to_string()),
                ("live", v.live.to_string()),
                ("matched_roots", v.matched_roots.to_string()),
                ("deleted_records", v.deleted_records.to_string()),
                ("removed_files", v.removed_files.to_string()),
                ("removed_dirs", v.removed_dirs.to_string()),
                ("removed_symlinks", v.removed_symlinks.to_string()),
                ("logical_bytes", v.logical_bytes.to_string()),
                ("fs_nodes_touched", v.fs_nodes_touched.to_string()),
                ("fs_nodes_removed", v.fs_nodes_removed.to_string()),
                ("closure_only", v.closure_only.to_string()),
                ("extentref_modified", v.extentref_modified.to_string()),
            ])
        })
        .collect();
    let bands_json = nullable(plan.bands.as_ref(), |b| {
        object([
            ("size", b.size.to_string()),
            ("candidates", b.candidates.to_string()),
            ("newly_free", b.newly_free.to_string()),
            ("free_after", b.free_after.to_string()),
            ("reclaimable_bytes", (b.newly_free * b.size).to_string()),
        ])
    });
    let refusals_json: Vec<String> = plan.refusals.iter().map(|r| quote(r)).collect();

    Ok(object([
        ("admitted", plan.admitted().to_string()),
        ("digest", quote(&plan.digest)),
        ("volume", quote(&plan.volume_name)),
        ("xid", plan.xid.to_string()),
        ("checkpoint_block", plan.checkpoint_block.to_string()),
        ("freed_data_blocks", plan.freed_data_blocks.to_string()),
        ("freed_data_bytes", (plan.freed_data_blocks * BLOCK).to_string()),
        ("held_by_live_blocks", plan.held_by_live_blocks.to_string()),
        ("held_by_live_bytes", (plan.held_by_live_blocks * BLOCK).to_string()),
        (
            "unique_fs_nodes_replaced",
            plan.total_unique_fs_nodes_replaced.to_string(),
        ),
        (
            "unique_fs_nodes_removed",
            plan.total_unique_fs_nodes_removed.to_string(),
        ),
        ("bands", bands_json),
        ("refusals", array(refusals_json)),
        ("views", array(views_json)),
    ]))
}

fn cmd_commit(image: &str, rest: &[String]) -> Result<String> {
    let parsed = parse_flags(rest, true)?;
    require(
        parsed.commit_flag,
        "refusing to write without explicit --commit flag",
    )?;
    let digest = parsed
        .plan_digest
        .as_deref()
        .ok_or("refusing to write without --plan DIGEST (run `apfs-prune plan` first)")?;
    let report = commit_prune(image, &parsed.opts, digest, parsed.journal.as_deref())?;
    Ok(object([
        ("status", quote("committed")),
        ("plan_digest", quote(&report.plan_digest)),
        ("old_xid", report.old_xid.to_string()),
        ("new_xid", report.new_xid.to_string()),
        ("new_checkpoint_block", report.new_checkpoint_block.to_string()),
        ("snapshots_edited", report.snapshots_edited.to_string()),
        ("live_edited", report.live_edited.to_string()),
        ("stage1_blocks_written", report.stage1_blocks_written.to_string()),
        ("freed_data_blocks", report.freed_data_blocks.to_string()),
        ("freed_data_bytes", (report.freed_data_blocks * BLOCK).to_string()),
        ("allocated_main_blocks", report.allocated_main_blocks.to_string()),
        ("allocated_ip_blocks", report.allocated_ip_blocks.to_string()),
        ("journal", nullable(report.journal_path.as_ref(), |p| quote(p))),
    ]))
}

fn cmd_undo(image: &str, rest: &[String]) -> Result<String> {
    let mut journal = None;
    let mut commit_flag = false;
    let mut it = rest.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--journal" => journal = Some(it.next().ok_or("missing PATH for --journal")?.clone()),
            "--commit" => commit_flag = true,
            _ => return Err(format!("unexpected argument {arg}")),
        }
    }
    require(commit_flag, "refusing undo without --commit")?;
    let jpath = journal.as_deref().ok_or("missing --journal PATH")?;
    let (restored_xid, blocks) = undo_prune(image, jpath)?;
    Ok(object([
        ("status", quote("restored")),
        ("restored_xid", restored_xid.to_string()),
        ("blocks_restored", blocks.to_string()),
    ]))
}
