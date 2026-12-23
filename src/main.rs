//! `bp`: set up, check and look after storage.

mod ask;
mod check;
mod detect;
mod disk_check;
mod doctor;
mod host;
mod model;
mod ops;
mod plan;
mod render;
mod safety;
mod smart;
mod timeutil;

use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use serde_json::json;

use host::{Host, SystemHost};
use model::{Inventory, JSON_VERSION};

/// Exit codes shared by all commands (`check` will use 0-3 as in the spec).
const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 64;

#[derive(Parser)]
#[command(
    name = "bp",
    version = env!("BP_VERSION"),
    about = "Set up, check and look after storage",
    max_term_width = 100
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct Global {
    /// Output JSON (stable, versioned schema)
    #[arg(long, global = true)]
    json: bool,
    /// Print every command bp runs
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Never use `sudo -n` for commands that need root
    #[arg(long, global = true)]
    no_sudo: bool,
    /// Never prompt or start a wizard
    #[arg(long, global = true)]
    no_input: bool,
    /// No colors (bp doesn't use colors yet)
    #[arg(long, global = true)]
    no_color: bool,
    /// Show the commands and file edits a change would make, and stop
    #[arg(short = 'n', long, global = true)]
    dry_run: bool,
    /// Don't ask before changes that erase data
    #[arg(short, long, global = true)]
    yes: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Volumes, arrays and disks, one table each (--tree: each array as a tree)
    Ls(LsArgs),
    /// Health check of every array (or the ones named) and their disks.
    /// Exit code: 0 ok, 1 warning, 2 critical, 3 unknown
    Check {
        /// Arrays or disks to check (default: all arrays and all disks, unused ones too)
        arrays: Vec<String>,
    },
    /// Physical disks
    Disk(DiskArgs),
    /// Arrays, one line each: layout, state, size, used, free (alone: same as `ls`)
    Array(ArrayArgs),
    /// Volumes (datasets, zvols, subvolumes, LVs, mergerfs mounts) with their array
    /// (alone: same as `ls`)
    Volume(VolumeArgs),
    /// Which backend tools are installed, and how to install the missing ones
    Doctor,
    /// ZFS pools and datasets
    Zfs(BackendArgs<ops::zfs::ZfsCmd>),
    /// md arrays (Linux software RAID)
    Mdadm(BackendArgs<ops::mdadm::MdadmCmd>),
    /// LVM volume groups and logical volumes (on md arrays for redundancy)
    Lvm(BackendArgs<ops::lvm::LvmCmd>),
    /// Btrfs filesystems and subvolumes
    Btrfs(BackendArgs<ops::btrfs::BtrfsCmd>),
    /// LUKS2 encryption: format, open, close, keys, header backup
    Luks(BackendArgs<ops::luks::LuksCmd>),
    /// SnapRAID parity over mounted disks: init, sync, scrub, fix, status
    Snapraid(BackendArgs<ops::snapraid::SnapraidCmd>),
    /// mergerfs pools of mounted disks: create, branch add/remove, destroy
    Mergerfs(BackendArgs<ops::mergerfs::MergerfsCmd>),
    /// Snapshots of ZFS datasets and Btrfs subvolumes, with retention (alone: list targets)
    Snapshot(SnapshotArgs),
    /// Scrub arrays (ZFS, md, Btrfs, SnapRAID): start, follow, stop (alone: each array's scrub state)
    Scrub(ops::scrub::ScrubArgs),
    /// Benchmark a volume or a disk with fio: 4K random and 1M sequential, read and write
    Bench(ops::bench::BenchArgs),
    /// Say what is wrong with an array and walk through the fix (replace, online, rebuild)
    Repair(ops::diagnose::RepairArgs),
    /// Swap a disk of any array for a new one (the old one may already be gone); runs the backend's own replace
    Replace(ops::repair::ReplaceArgs),
    /// Resilver/rebuild progress of every array, or follow one until it ends
    Rebuild(ops::repair::RebuildArgs),
    /// Export everything about this box as JSON (arrays, disks, snapshots, schedules, ...), or turn such a file into a rebuild script
    Config(ConfigArgs),
    /// Timers for the tasks in /etc/blockplane/config.json (snapshots, scrubs, checks)
    Schedule(ScheduleArgs),
    /// Guided setup in a full-screen view: disks, layout, volumes, mounts, schedules, then review and run
    Configure(ops::configure::ConfigureArgs),
}

/// A backend's commands. Alone (`bp zfs`), it lists what the backend has and
/// shows its commands.
#[derive(Args)]
struct BackendArgs<T: Subcommand> {
    #[command(subcommand)]
    cmd: Option<T>,
}

#[derive(Args)]
struct ArrayArgs {
    #[command(subcommand)]
    cmd: Option<ArrayCmd>,
}

#[derive(Subcommand)]
enum ArrayCmd {
    /// One line per array (or just the one named)
    Ls { array: Option<String> },
}

#[derive(Args)]
struct VolumeArgs {
    #[command(subcommand)]
    cmd: Option<VolumeCmd>,
}

#[derive(Subcommand)]
enum VolumeCmd {
    /// Every volume (or only one array's), with the array it lives on
    Ls { array: Option<String> },
    /// Unmount a volume (subvolume, LV, filesystem on md or LUKS, mergerfs pool) by
    /// its mount point. Its /etc/fstab line is commented out, so it stays unmounted
    /// after a reboot; `bp volume mount` brings it back. Files stay
    Unmount { path: String },
    /// Mount a volume again at the mount point `bp volume unmount` left it, or one
    /// /etc/fstab lists; `--at NEW` mounts it somewhere else (its fstab line follows)
    Mount {
        path: String,
        #[arg(long)]
        at: Option<String>,
    },
    /// Move a mounted volume to another mount point: unmount, point its fstab line (or
    /// a ZFS dataset's mountpoint) at NEW, mount; put back if the new mount fails
    Move { from: String, to: String },
}

#[derive(Args)]
struct SnapshotArgs {
    #[command(subcommand)]
    cmd: Option<ops::snapshot::SnapshotCmd>,
}

#[derive(Args)]
struct ConfigArgs {
    #[command(subcommand)]
    cmd: ops::export::ConfigCmd,
    /// bp's config file (schedules), copied into the export
    #[arg(long, default_value = ops::schedule::CONFIG, global = true)]
    config: String,
}

#[derive(Args)]
struct ScheduleArgs {
    #[command(subcommand)]
    cmd: ops::schedule::ScheduleCmd,
    /// The config file
    #[arg(long, default_value = ops::schedule::CONFIG, global = true)]
    config: String,
}

#[derive(Args)]
struct LsArgs {
    /// Show only this array (`name` or `backend:name`)
    array: Option<String>,
    /// One line per array and disk (the older summary table)
    #[arg(short, long, conflicts_with = "array")]
    table: bool,
    /// The tree: each array with its disks and volumes
    #[arg(long, conflicts_with = "table")]
    tree: bool,
    /// In the tree, only the disks side (implies --tree)
    #[arg(long, conflicts_with = "volumes")]
    disks: bool,
    /// In the tree, only the volumes side (implies --tree)
    #[arg(long)]
    volumes: bool,
    /// More disk identity: WWN and by-id path
    #[arg(short, long)]
    long: bool,
}

/// `bp disk` on its own lists disks, so its flags work there too.
#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
struct DiskArgs {
    #[command(subcommand)]
    cmd: Option<DiskCmd>,
    #[command(flatten)]
    ls: DiskLsArgs,
}

#[derive(Args, Clone)]
struct DiskLsArgs {
    /// Only disks nothing uses
    #[arg(short, long)]
    free: bool,
    /// More identity columns: WWN, firmware, by-id path
    #[arg(short, long)]
    long: bool,
}

#[derive(Subcommand)]
enum DiskCmd {
    /// Every disk and what uses it (the default)
    Ls(DiskLsArgs),
    /// Run a SMART self-test and follow it to the end.
    /// Exit code: 0 passed, 2 failed, 3 could not run
    Check(DiskCheckArgs),
    /// Test new disks before use: SMART short test, badblocks write test (erases
    /// the disk), SMART long test, error counters compared. Days on big disks
    #[command(name = "burn-in")]
    BurnIn(ops::burnin::BurnInArgs),
    /// Identity, stable names, partitions, what uses it, SMART summary
    Info {
        /// Disk name (`sda`), path (`/dev/sda`) or by-id name (left out: pick)
        disk: Option<String>,
    },
    /// One partition over the whole disk, a filesystem (XFS unless --fs), and with
    /// --mount an fstab line by UUID and the mount
    #[command(after_help = "  bp disk format sdk --mount /mnt/disk4            XFS
  bp disk format sdk --fs ext4 --mount /mnt/disk4  ext4 (can shrink later; XFS can't)
A disk with old signatures is erased after you type its name; one in use is refused.")]
    Format {
        /// Disk (left out: picked from the free disks)
        disk: Option<String>,
        /// xfs (default), ext4 or btrfs
        #[arg(long, visible_alias = "type")]
        fs: Option<String>,
        /// Mount it here and add it to /etc/fstab (nofail)
        #[arg(short, long)]
        mount: Option<String>,
        /// Filesystem label
        #[arg(short = 'L', long)]
        label: Option<String>,
    },
    /// Mount the filesystem a disk already has (fstab line by UUID, nofail), keeping
    /// its files: for a data disk to pool with mergerfs or SnapRAID
    #[command(
        after_help = "  bp disk mount sdk                  at the next free /mnt/diskN
  bp disk mount sdk /mnt/media1      there
  bp disk mount sdk2                 a partition, when the disk has several filesystems"
    )]
    Mount {
        /// Disk or partition (left out: picked from the disks with a filesystem that isn't mounted)
        disk: Option<String>,
        /// Where (default: the next free /mnt/diskN)
        mount: Option<String>,
    },
    /// Unmount a data disk's filesystem (or one partition's) and drop its fstab line;
    /// the files stay (`bp disk mount` mounts it again)
    Unmount {
        /// Disk or partition
        disk: String,
    },
    /// Take an array's member out on purpose (before pulling it): ZFS offline, md
    /// fail + remove, a mergerfs branch out of the pool
    Offline(ops::repair::DiskStateArgs),
    /// Bring a member back: ZFS online (resilvers what it missed), md add, a mergerfs
    /// branch back into the pool
    Online(ops::repair::DiskStateArgs),
    /// Make a used data disk free: erase its partitions and signatures so a create
    /// can take it. Never the system's disk or an array member
    Wipe {
        /// Disk (left out: picked from the used, non-system ones)
        disk: Option<String>,
        /// Unmount what is mounted from it (and drop its fstab lines) without a
        /// terminal or with --yes; at a terminal the typed disk name confirms it
        #[arg(long)]
        unmount: bool,
        /// Also write zeros over the whole disk (slow)
        #[arg(long)]
        zero: bool,
    },
}

#[derive(Args)]
struct DiskCheckArgs {
    /// Disks (`sda`, `/dev/sda` or a by-id name); several run in parallel (left out: pick)
    disks: Vec<String>,
    /// Short self-test, about 2 minutes (default)
    #[arg(long, group = "kind")]
    short: bool,
    /// Long (extended) self-test: reads the whole disk, hours
    #[arg(long, group = "kind")]
    long: bool,
    /// Conveyance self-test, where the disk supports it
    #[arg(long, group = "kind")]
    conveyance: bool,
    /// Start the test and return; it keeps running on the disk
    #[arg(long, group = "mode")]
    no_wait: bool,
    /// Show the running test's progress, or the last result
    #[arg(long, group = "mode")]
    status: bool,
    /// Abort a running self-test
    #[arg(long, group = "mode")]
    abort: bool,
    /// Write the full SMART report (smartctl -x) and the result to this file
    #[arg(short, long, value_name = "FILE")]
    output: Option<std::path::PathBuf>,
}

/// Where bp records disk tests (and later scrubs).
pub const HISTORY: &str = "/var/lib/blockplane/history.jsonl";

struct Failure(String);

fn main() -> ExitCode {
    use clap::{CommandFactory, FromArgMatches};
    let parsed = grouped_help(Cli::command())
        .try_get_matches()
        .and_then(|m| Cli::from_arg_matches(&m));
    let cli = match parsed {
        Ok(c) => c,
        Err(e) => {
            use clap::error::ErrorKind::*;
            let code = match e.kind() {
                DisplayHelp | DisplayVersion => 0,
                _ => EXIT_USAGE,
            };
            let _ = e.print();
            return ExitCode::from(code);
        }
    };
    let host = SystemHost::new(cli.global.verbose, !cli.global.no_sudo);
    let json = cli.global.json;
    // `check` reports "couldn't check" as unknown (3), like monitoring plugins.
    let err_code = if matches!(
        cli.cmd,
        Cmd::Check { .. }
            | Cmd::Disk(DiskArgs {
                cmd: Some(DiskCmd::Check(_) | DiskCmd::BurnIn(_)),
                ..
            })
    ) {
        3
    } else {
        EXIT_ERROR
    };
    match run(&cli, &host) {
        Ok(code) => ExitCode::from(code),
        Err(Failure(msg)) => {
            if json {
                println!(
                    "{}",
                    json!({"version": JSON_VERSION, "type": "error", "code": err_code, "message": msg})
                );
            } else {
                eprintln!("bp: {msg}");
            }
            ExitCode::from(err_code)
        }
    }
}

fn run(cli: &Cli, host: &dyn Host) -> Result<u8, Failure> {
    let json = cli.global.json;
    let ctx = || ops::Ctx {
        host,
        exec: plan::Exec {
            dry_run: cli.global.dry_run,
            yes: cli.global.yes,
            json,
            no_input: cli.global.no_input || json,
        },
    };
    match &cli.cmd {
        Cmd::Zfs(a) => match &a.cmd {
            Some(c) => ops::zfs::run(&ctx(), c).map_err(Failure),
            None => bare(json, "zfs", || ops::zfs::run(&ctx(), &ops::zfs::ZfsCmd::Ls)),
        },
        Cmd::Lvm(a) => match &a.cmd {
            Some(c) => ops::lvm::run(&ctx(), c).map_err(Failure),
            None => bare(json, "lvm", || ops::lvm::run(&ctx(), &ops::lvm::LvmCmd::Ls)),
        },
        Cmd::Mdadm(a) => match &a.cmd {
            Some(c) => ops::mdadm::run(&ctx(), c).map_err(Failure),
            None => bare(json, "mdadm", || {
                ops::mdadm::run(&ctx(), &ops::mdadm::MdadmCmd::Ls)
            }),
        },
        Cmd::Btrfs(a) => match &a.cmd {
            Some(c) => ops::btrfs::run(&ctx(), c).map_err(Failure),
            None => bare(json, "btrfs", || {
                ops::btrfs::run(&ctx(), &ops::btrfs::BtrfsCmd::Ls)
            }),
        },
        Cmd::Luks(a) => match &a.cmd {
            Some(c) => ops::luks::run(&ctx(), c).map_err(Failure),
            None => bare(json, "luks", || {
                ops::luks::run(&ctx(), &ops::luks::LuksCmd::Ls)
            }),
        },
        Cmd::Mergerfs(a) => match &a.cmd {
            Some(c) => ops::mergerfs::run(&ctx(), c).map_err(Failure),
            None => bare(json, "mergerfs", || {
                ops::mergerfs::run(&ctx(), &ops::mergerfs::MergerfsCmd::Ls)
            }),
        },
        Cmd::Snapraid(a) => match &a.cmd {
            Some(c) => ops::snapraid::run(&ctx(), c).map_err(Failure),
            None => bare(json, "snapraid", || {
                ops::snapraid::run(&ctx(), &ops::snapraid::SnapraidCmd::Ls)
            }),
        },
        Cmd::Snapshot(a) => ops::snapshot::run(&ctx(), a.cmd.as_ref()).map_err(Failure),
        Cmd::Scrub(a) => ops::scrub::run(&ctx(), a).map_err(Failure),
        Cmd::Bench(a) => ops::bench::run(&ctx(), a).map_err(Failure),
        Cmd::Repair(a) => ops::diagnose::repair(&ctx(), a).map_err(Failure),
        Cmd::Replace(a) => ops::repair::replace(&ctx(), a).map_err(Failure),
        Cmd::Rebuild(a) => ops::repair::rebuild(&ctx(), a).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Offline(a)),
            ..
        }) => ops::repair::set_online(&ctx(), a, false).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Online(a)),
            ..
        }) => ops::repair::set_online(&ctx(), a, true).map_err(Failure),
        Cmd::Config(a) => ops::export::run(&ctx(), &a.cmd, &a.config).map_err(Failure),
        Cmd::Schedule(a) => ops::schedule::run(&ctx(), &a.cmd, &a.config).map_err(Failure),
        Cmd::Configure(a) => ops::configure::run(&ctx(), a).map_err(Failure),
        Cmd::Array(a) => {
            let inv = load(host, json);
            let name = match &a.cmd {
                Some(ArrayCmd::Ls { array }) => array.as_deref(),
                None => None,
            };
            let selected: Vec<&model::Array> = match name {
                Some(n) => vec![find_array(&inv, n)?],
                None => inv.arrays.iter().collect(),
            };
            if json {
                let v: Vec<_> = selected.iter().map(|a| render::array_json(a)).collect();
                print_json(json!({"version": model::JSON_VERSION, "arrays": v}));
            } else if selected.is_empty() {
                println!("{}", render::indent("no arrays found\n").trim_end());
            } else {
                print!(
                    "{}",
                    render::indent(&render::array_table(&selected, color_on(cli), is_tty()))
                );
            }
            Ok(0)
        }
        Cmd::Volume(VolumeArgs {
            cmd: Some(VolumeCmd::Unmount { path }),
        }) => ops::format::run_volume(&ctx(), path, false, None).map_err(Failure),
        Cmd::Volume(VolumeArgs {
            cmd: Some(VolumeCmd::Move { from, to }),
        }) => ops::format::run_volume_move(&ctx(), from, to).map_err(Failure),
        Cmd::Volume(VolumeArgs {
            cmd: Some(VolumeCmd::Mount { path, at }),
        }) => ops::format::run_volume(&ctx(), path, true, at.as_deref()).map_err(Failure),
        Cmd::Volume(a) => {
            let inv = load(host, json);
            let name = match &a.cmd {
                Some(VolumeCmd::Ls { array }) => array.as_deref(),
                _ => None,
            };
            let selected: Vec<&model::Array> = match name {
                Some(n) => vec![find_array(&inv, n)?],
                None => inv.arrays.iter().collect(),
            };
            // Filesystems on disks no array uses: only in the full list.
            let loose: &[model::Volume] = if name.is_none() { &inv.volumes } else { &[] };
            if json {
                let v: Vec<_> = selected
                    .iter()
                    .flat_map(|a| {
                        a.volumes
                            .iter()
                            .map(move |v| render::volume_json(Some(a), v))
                    })
                    .chain(loose.iter().map(|v| render::volume_json(None, v)))
                    .collect();
                print_json(json!({"version": model::JSON_VERSION, "volumes": v}));
            } else {
                print!(
                    "{}",
                    render::indent(&render::volume_table(&selected, loose, is_tty()))
                );
            }
            Ok(0)
        }
        Cmd::Ls(a) => {
            let inv = load(host, json);
            let side = if a.disks {
                render::Side::Disks
            } else if a.volumes {
                render::Side::Volumes
            } else {
                render::Side::Both
            };
            let selected: Vec<&model::Array> = match &a.array {
                Some(name) => vec![find_array(&inv, name)?],
                None => inv.arrays.iter().collect(),
            };
            if json {
                let free: Vec<&str> = inv
                    .disks
                    .iter()
                    .filter(|d| d.is_free())
                    .map(|d| d.name.as_str())
                    .collect();
                // Full details of the disks shown: those of the selected arrays, and
                // the free ones when listing everything.
                let mut names: Vec<String> = vec![];
                for x in &selected {
                    collect_disks(&x.disks, &mut names);
                }
                let disks: Vec<&model::Disk> = inv
                    .disks
                    .iter()
                    .filter(|d| names.contains(&d.name) || (a.array.is_none() && d.is_free()))
                    .collect();
                print_json(
                    json!({"version": JSON_VERSION, "arrays": selected, "disks": disks, "free_disks": free, "notes": inv.notes}),
                );
            } else if a.table {
                print!("{}", render::indent(&render::ls_table(&inv, view(a.long))));
            } else if !(a.tree || a.disks || a.volumes) {
                // The three flat lists, top of the stack down: volumes, arrays, disks.
                let (lines, color) = (is_tty(), color_on(cli));
                let mut names: Vec<String> = vec![];
                for x in &selected {
                    collect_disks(&x.disks, &mut names);
                }
                let disks: Vec<&model::Disk> = inv
                    .disks
                    .iter()
                    .filter(|d| a.array.is_none() || names.contains(&d.name))
                    .collect();
                let mut parts = vec![];
                let loose: &[model::Volume] = if a.array.is_none() { &inv.volumes } else { &[] };
                if selected.iter().any(|x| !x.volumes.is_empty()) || !loose.is_empty() {
                    parts.push(format!(
                        "VOLUMES\n{}",
                        render::indent(&render::volume_table(&selected, loose, lines))
                    ));
                }
                if !selected.is_empty() {
                    parts.push(format!(
                        "ARRAYS\n{}",
                        render::indent(&render::array_table(&selected, color, lines))
                    ));
                }
                if !disks.is_empty() {
                    let groups = render::disk_groups(&inv, &disks);
                    parts.push(format!(
                        "DISKS\n{}",
                        render::indent(&render::disk_table(&groups, view(a.long), lines, color))
                    ));
                }
                if parts.is_empty() {
                    println!("    no arrays or disks found");
                }
                print!("{}", render::indent(&parts.join("\n\n")));
            } else {
                let trees: Vec<String> = selected
                    .iter()
                    .map(|x| render::tree(x, &inv, side, view(a.long)))
                    .collect();
                print!("{}", render::indent(&trees.join("\n")));
                if selected.is_empty() {
                    println!("    no arrays found");
                }
                if a.array.is_none() {
                    print!("{}", render::indent(&render::others(&inv)));
                }
            }
            Ok(0)
        }
        Cmd::Disk(DiskArgs {
            cmd: cmd @ (None | Some(DiskCmd::Ls(_))),
            ls,
        }) => {
            let a = match cmd {
                Some(DiskCmd::Ls(a)) => a,
                _ => ls,
            };
            let free = &a.free;
            let inv = load(host, json);
            let disks: Vec<&model::Disk> =
                inv.disks.iter().filter(|d| !free || d.is_free()).collect();
            if json {
                print_json(json!({"version": JSON_VERSION, "disks": disks, "notes": inv.notes}));
            } else if disks.is_empty() {
                println!(
                    "{}",
                    if *free {
                        "no free disks"
                    } else {
                        "no disks found"
                    }
                );
            } else {
                use std::io::IsTerminal;
                let groups = render::disk_groups(&inv, &disks);
                let lines = std::io::stdout().is_terminal();
                let color = lines && !cli.global.no_color && std::env::var_os("NO_COLOR").is_none();
                print!(
                    "{}",
                    render::indent(&render::disk_table(&groups, view(a.long), lines, color))
                );
            }
            Ok(0)
        }
        Cmd::Check { arrays } => {
            let inv = load(host, json);
            // Names are arrays, or disks (`sdf`, `/dev/sdf`) when no array has that name.
            let mut selected: Vec<&model::Array> = vec![];
            let mut disks: Vec<String> = vec![];
            if arrays.is_empty() {
                selected = inv.arrays.iter().collect();
            }
            for n in arrays {
                match find_array(&inv, n) {
                    Ok(a) => selected.push(a),
                    Err(e) => match find_disk(&inv, n) {
                        Ok(d) => disks.push(d.name.clone()),
                        Err(_) => return Err(e),
                    },
                }
            }
            let r = check::run(
                host,
                &inv,
                &selected,
                &disks,
                arrays.is_empty(),
                check::Limits::default(),
                timeutil::now(),
            );
            if json {
                print_json(json!({"version": JSON_VERSION, "check": r}));
            } else {
                print!("{}", check::render(&r));
            }
            Ok(r.exit)
        }
        Cmd::Doctor => {
            let r = doctor::report(host);
            if json {
                print_json(json!({"version": JSON_VERSION, "doctor": r}));
            } else {
                print!("{}", doctor::render(&r));
            }
            if r.tools.iter().any(|c| c.area == "core" && !c.found) {
                return Err(Failure(
                    "lsblk is missing; bp can't list disks without it".into(),
                ));
            }
            Ok(0)
        }
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Check(a)),
            ..
        }) => {
            let c = ctx();
            let mut f = ask::Fill::new(&c);
            let picked = f
                .pick_many(
                    &a.disks,
                    "disks",
                    "disks to test",
                    ask::all_disks(&c.machine()),
                    1,
                )
                .map_err(Failure)?;
            f.done();
            let inv = detect::inventory(host);
            let names: Vec<String> = picked
                .iter()
                .map(|d| find_disk(&inv, d).map(|x| x.name.clone()))
                .collect::<Result<_, _>>()?;
            let kind = if a.long {
                disk_check::Kind::Long
            } else if a.conveyance {
                disk_check::Kind::Conveyance
            } else {
                disk_check::Kind::Short
            };
            let o = disk_check::Opts {
                kind,
                no_wait: a.no_wait,
                status: a.status,
                abort: a.abort,
                out: a.output.clone(),
                json,
                poll: None,
                history: Some(HISTORY.into()),
            };
            disk_check::run(host, &names, &o).map_err(Failure)
        }
        Cmd::Disk(DiskArgs {
            cmd:
                Some(DiskCmd::Format {
                    disk,
                    fs,
                    mount,
                    label,
                }),
            ..
        }) => ops::format::run(&ctx(), disk, fs, mount, label).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::BurnIn(a)),
            ..
        }) => ops::burnin::run(&ctx(), a).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Mount { disk, mount }),
            ..
        }) => ops::format::run_mount(&ctx(), disk, mount).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Unmount { disk }),
            ..
        }) => ops::format::run_unmount(&ctx(), disk).map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd:
                Some(DiskCmd::Wipe {
                    disk,
                    unmount,
                    zero,
                }),
            ..
        }) => ops::wipe::run(
            &ctx(),
            &ops::wipe::Wipe {
                disk: disk.clone(),
                unmount: *unmount,
                zero: *zero,
            },
        )
        .map_err(Failure),
        Cmd::Disk(DiskArgs {
            cmd: Some(DiskCmd::Info { disk }),
            ..
        }) => {
            let c = ctx();
            let mut f = ask::Fill::new(&c);
            let disk = f
                .pick(disk, "disk", "disks", ask::all_disks(&c.machine()), None)
                .map_err(Failure)?;
            f.done();
            let inv = load(host, json);
            let d = find_disk(&inv, &disk)?;
            let sm = smart::read(host, &d.name);
            if json {
                let mut v = serde_json::to_value(d).unwrap();
                v["smart"] = serde_json::to_value(&sm).unwrap();
                print_json(json!({"version": JSON_VERSION, "disk": v}));
            } else {
                print!("{}", disk_info(d, &sm));
            }
            Ok(0)
        }
    }
}

fn load(host: &dyn Host, json: bool) -> Inventory {
    let mut inv = detect::inventory(host);
    detect::sort_arrays(&mut inv.arrays);
    if !json {
        for n in &inv.notes {
            eprintln!("note: {n}");
        }
    }
    inv
}

fn view(long: bool) -> render::View {
    render::View {
        long,
        now: timeutil::now(),
    }
}

fn collect_disks(nodes: &[model::DiskNode], out: &mut Vec<String>) {
    for n in nodes {
        match n {
            model::DiskNode::Group { children, .. } => collect_disks(children, out),
            model::DiskNode::Member(m) => out.extend(m.disk.clone()),
        }
    }
}

fn print_json(v: serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(&v).unwrap());
}

/// A backend on its own: its list, then one line per noun with its verbs. A list
/// that fails (tool missing) still shows the commands.
fn bare(json: bool, name: &str, list: impl FnOnce() -> Result<u8, String>) -> Result<u8, Failure> {
    if json {
        return list().map_err(Failure);
    }
    let code = match list() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("bp: {e}");
            1
        }
    };
    print!("\n\n{}", commands_block(name));
    Ok(code)
}

/// `Commands:` for `bp NAME`: a line for NAME's own verbs, then one per noun.
fn commands_block(name: &str) -> String {
    use clap::CommandFactory;
    let root = Cli::command();
    let Some(cmd) = root.find_subcommand(name) else {
        return String::new();
    };
    let visible = |c: &clap::Command| c.get_name() != "help" && !c.is_hide_set();
    let mut rows: Vec<(String, String)> = vec![];
    let verbs: Vec<&str> = cmd
        .get_subcommands()
        .filter(|c| visible(c) && !c.has_subcommands())
        .map(|c| c.get_name())
        .collect();
    if !verbs.is_empty() {
        rows.push((format!("bp {name}"), verbs.join(", ")));
    }
    for noun in cmd
        .get_subcommands()
        .filter(|c| visible(c) && c.has_subcommands())
    {
        let verbs: Vec<&str> = noun
            .get_subcommands()
            .filter(|c| visible(c))
            .map(|c| c.get_name())
            .collect();
        rows.push((format!("bp {name} {}", noun.get_name()), verbs.join(", ")));
    }
    let w = rows.iter().map(|(l, _)| l.len()).max().unwrap_or(0);
    let mut out = String::from("Commands:\n");
    for (l, v) in rows {
        out.push_str(&format!("    {l:<w$}  {v}\n"));
    }
    out.push_str(&format!("\nRun \"bp {name} <cmd> --help\" for details.\n"));
    out
}

/// The top-level commands, grouped. clap has one heading for all subcommands, so
/// `bp --help` gets its own template.
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Inspect",
        &[
            "ls", "array", "volume", "disk", "check", "bench", "config", "doctor",
        ],
    ),
    (
        "Maintain",
        &[
            "scrub", "repair", "replace", "rebuild", "snapshot", "schedule",
        ],
    ),
    (
        "Configure",
        &[
            "configure",
            "zfs",
            "mdadm",
            "lvm",
            "btrfs",
            "luks",
            "mergerfs",
            "snapraid",
        ],
    ),
];

fn grouped_help(cmd: clap::Command) -> clap::Command {
    let about = |n: &str| {
        cmd.find_subcommand(n)
            .and_then(|c| c.get_about())
            .map(|a| a.to_string())
            .unwrap_or_default()
    };
    let w = GROUPS
        .iter()
        .flat_map(|(_, ns)| ns.iter().map(|n| n.len()))
        .max()
        .unwrap_or(0);
    let mut t = String::from("{about-with-newline}\n{usage-heading} {usage}\n");
    for (group, names) in GROUPS {
        t.push_str(&format!("\n{group}:\n"));
        for n in *names {
            t.push_str(&format!("  {n:<w$}  {}\n", about(n)));
        }
    }
    t.push_str("\nOptions:\n{options}{after-help}");
    cmd.help_template(t)
}

fn is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
}

fn color_on(cli: &Cli) -> bool {
    use std::io::IsTerminal;
    !cli.global.no_color
        && !cli.global.json
        && std::env::var_os("NO_COLOR").is_none()
        && std::io::stdout().is_terminal()
}

fn find_array<'a>(inv: &'a Inventory, name: &str) -> Result<&'a model::Array, Failure> {
    let (backend, n) = match name.split_once(':') {
        Some((b, n)) => (Some(b), n),
        None => (None, name),
    };
    let hits: Vec<&model::Array> = inv
        .arrays
        .iter()
        .filter(|a| {
            a.name == n && backend.is_none_or(|b| a.backends.iter().any(|x| x.as_str() == b))
        })
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(Failure(format!("no array named {name}; see `bp ls`"))),
        _ => Err(Failure(format!(
            "{name} is ambiguous; use one of: {}",
            hits.iter()
                .map(|a| format!("{}:{}", a.backends[0].as_str(), a.name))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

fn find_disk<'a>(inv: &'a Inventory, arg: &str) -> Result<&'a model::Disk, Failure> {
    let n = arg
        .trim_start_matches("/dev/disk/by-id/")
        .trim_start_matches("/dev/");
    inv.disks
        .iter()
        .find(|d| {
            d.name == n
                || d.by_id
                    .as_deref()
                    .is_some_and(|b| b.ends_with(&format!("/{n}")))
        })
        .ok_or_else(|| Failure(format!("no disk {arg}; see `bp disk ls`")))
}

fn disk_info(d: &model::Disk, sm: &smart::Smart) -> String {
    use render::size;
    let mut rows: Vec<Vec<String>> = vec![];
    let mut kv = |k: &str, v: String| rows.push(vec![format!("{k}:"), v]);
    kv("disk", format!("/dev/{}", d.name));
    kv("by-id", d.by_id.clone().unwrap_or_else(|| "-".into()));
    kv("size", format!("{} ({} bytes)", size(d.size), d.size));
    kv(
        "type",
        format!(
            "{}{}",
            d.kind,
            d.transport
                .as_ref()
                .map(|t| format!(", {t}"))
                .unwrap_or_default()
        ),
    );
    kv("model", render::model(d));
    kv("serial", d.serial.clone().unwrap_or_else(|| "-".into()));
    kv("wwn", d.wwn.clone().unwrap_or_else(|| "-".into()));
    kv("firmware", d.firmware.clone().unwrap_or_else(|| "-".into()));
    kv("used by", render::used_by(d, true));
    match &sm.unavailable {
        Some(why) => kv("smart", format!("unavailable: {why}")),
        None => {
            let mut parts = vec![match sm.passed {
                Some(true) => "passed".to_string(),
                Some(false) => "FAILED".to_string(),
                None => "no verdict".to_string(),
            }];
            if let Some(t) = sm.temperature_c {
                parts.push(format!("{t}°C"));
            }
            if let Some(h) = sm.power_on_hours {
                parts.push(format!("{h} h powered on"));
            }
            for (name, v) in [
                ("reallocated", sm.reallocated_sectors),
                ("pending", sm.pending_sectors),
                ("uncorrectable", sm.offline_uncorrectable),
                ("media errors", sm.media_errors),
            ] {
                if let Some(v) = v {
                    parts.push(format!("{name} {v}"));
                }
            }
            if let Some(p) = sm.percentage_used {
                parts.push(format!("{p}% worn"));
            }
            kv("smart", parts.join(", "));
        }
    }
    let mut out = render::table(&rows);
    if !d.partitions.is_empty() {
        out.push_str("\npartitions:\n");
        let mut prow = vec![
            ["NAME", "SIZE", "FSTYPE", "LABEL", "MOUNTPOINT"]
                .map(String::from)
                .to_vec(),
        ];
        for p in &d.partitions {
            let dash = || "-".to_string();
            prow.push(vec![
                p.name.clone(),
                size(p.size),
                p.fstype.clone().unwrap_or_else(dash),
                p.label.clone().unwrap_or_else(dash),
                p.mountpoint.clone().unwrap_or_else(dash),
            ]);
        }
        out.push_str(&render::table(&prow));
    }
    out
}

#[cfg(test)]
mod help_tests {
    use super::*;
    use clap::CommandFactory;

    /// Every command shows up in exactly one group of `bp --help`.
    #[test]
    fn groups_cover_commands() {
        let cmd = Cli::command();
        let mut grouped: Vec<&str> = GROUPS.iter().flat_map(|(_, n)| n.iter().copied()).collect();
        grouped.sort();
        let mut all: Vec<&str> = cmd
            .get_subcommands()
            .map(|c| c.get_name())
            .filter(|n| *n != "help")
            .collect();
        all.sort();
        assert_eq!(grouped, all);
    }

    /// Never deeper than `bp BACKEND NOUN VERB`.
    #[test]
    fn depth() {
        fn walk(c: &clap::Command, d: usize, path: &str) {
            for s in c.get_subcommands().filter(|s| s.get_name() != "help") {
                let p = format!("{path} {}", s.get_name());
                assert!(d < 3, "too deep: {p}");
                walk(s, d + 1, &p);
            }
        }
        walk(&Cli::command(), 0, "bp");
    }

    #[test]
    fn bare_backend_commands() {
        let b = commands_block("zfs");
        assert!(b.contains("bp zfs pool "), "{b}");
        assert!(b.contains("clone, promote"), "{b}");
    }
}

#[cfg(test)]
mod tests;
