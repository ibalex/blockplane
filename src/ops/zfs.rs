//! `bp zfs`: pools and datasets, in ZFS words.

use clap::{Args, Subcommand};
use serde_json::json;

use super::{Ctx, parse_props, print_json};
use crate::ask::{self, Fill, Item};
use crate::model::{Array, Backend, DiskNode, JSON_VERSION};
use crate::plan::Plan;
use crate::safety::{self, Machine};

#[derive(Subcommand)]
pub enum ZfsCmd {
    /// List pools, then datasets, then volumes (zvols)
    Ls,
    /// Pools: create, destroy, import, export, add, ls, status
    #[command(subcommand)]
    Pool(PoolCmd),
    /// Datasets (filesystems): create, destroy, set, get, ls, clone, promote
    #[command(subcommand)]
    Dataset(DatasetCmd),
    /// Volumes (zvols, block devices for VMs and iSCSI): create, ls, resize, destroy, clone
    #[command(subcommand)]
    Volume(VolumeCmd),
}

#[derive(Subcommand)]
pub enum VolumeCmd {
    /// Make a volume: a block device at /dev/zvol/POOL/NAME
    #[command(after_help = "Example (a VM's OS disk):
  bp zfs volume create tank/vms/web01-os --size 40G --sparse --block-size 16K")]
    Create(VolumeCreate),
    /// Volumes with size, use, block size and device path
    Ls { under: Option<String> },
    /// Grow a volume (shrinking cuts off the end of the disk: needs --shrink)
    Resize {
        volume: Option<String>,
        /// New size, e.g. 60G
        size: Option<String>,
        /// Allow a smaller size (the data past it is lost)
        #[arg(long)]
        shrink: bool,
    },
    /// Destroy a volume (with -r, its snapshots and clones too)
    Destroy {
        volume: Option<String>,
        /// Also destroy its snapshots (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
    },
    /// New volume from a snapshot (a template OS disk for a new VM, say)
    Clone {
        /// VOLUME@SNAPSHOT (left out: picked)
        snapshot: Option<String>,
        /// The new volume, same pool (left out: asked)
        volume: Option<String>,
        /// Property (repeatable)
        #[arg(short = 'o', value_name = "PROP=VALUE")]
        props: Vec<String>,
    },
}

#[derive(Args)]
pub struct VolumeCreate {
    /// POOL/NAME (left out: parent picked, name asked)
    pub volume: Option<String>,
    /// Size, e.g. 40G (left out: asked)
    #[arg(short, long)]
    pub size: Option<String>,
    /// Thin provisioned: space is used only as it's written (no reservation)
    #[arg(long)]
    pub sparse: bool,
    /// volblocksize, fixed at creation (ZFS default 16K)
    #[arg(short, long, value_name = "SIZE")]
    pub block_size: Option<String>,
    /// Property (repeatable), e.g. `-o compression=zstd`
    #[arg(short = 'o', value_name = "PROP=VALUE")]
    pub props: Vec<String>,
}

#[derive(Subcommand)]
pub enum PoolCmd {
    /// Create a pool. The layout is written as in zpool: a keyword, then its disks
    #[command(after_help = "Layouts (disks as sdb, /dev/sdb or a by-id name):
  bp zfs pool create tank mirror sdb sdc                 two-way mirror
  bp zfs pool create tank mirror sdb sdc mirror sdd sde  two mirrors, striped (like RAID10)
  bp zfs pool create tank raidz1 sdb sdc sdd             single parity (raidz works too)
  bp zfs pool create tank raidz2 sdb sdc sdd sde         double parity
  bp zfs pool create tank raidz3 sdb sdc sdd sde sdf     triple parity
  bp zfs pool create tank sdb sdc                        plain stripe: no redundancy
Extra groups after the data vdevs:
  ... log mirror nvme0n1 nvme1n1   cache nvme2n1   spare sdg   special mirror sdh sdi
Preview first with: bp -n zfs pool create ...")]
    Create(PoolCreate),
    /// Destroy a pool and everything on it, and clear its disks for reuse
    Destroy {
        pool: Option<String>,
        /// Also destroy the datasets and zvols on it (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
        /// Leave the ZFS labels on the disks (the pool stays importable with
        /// `zpool import -D` until they are overwritten)
        #[arg(long)]
        keep_labels: bool,
    },
    /// Import a pool by name; without a name, list pools that can be imported
    Import { pool: Option<String> },
    /// Export a pool (unmount it and release its disks)
    Export { pool: Option<String> },
    /// Add vdevs to a pool: `mirror sdh sdi`, `log nvme1n1`, `spare sdj`
    #[command(
        after_help = "A single disk is never added to a raidz or mirror pool (the pool would
depend on it); widen a vdev with `bp zfs pool attach` instead."
    )]
    Add(PoolAdd),
    /// Add one disk to an existing vdev: widens a raidz, or adds a mirror copy
    #[command(
        after_help = "What it does depends on the vdev (see `bp zfs pool status POOL`):
  raidz1/2/3   widen it by one disk: more space, same parity (OpenZFS 2.3+).
               Data written before keeps its old data-to-parity ratio until rewritten.
  mirror       add another copy: more redundancy, no more space
  single disk  turn it into a two-way mirror
VDEV can be left out when the pool has one data vdev. It is a vdev name
(raidz2-0, mirror-0) or a disk in it.
  bp zfs pool attach tank sdh               the pool's only vdev
  bp zfs pool attach tank raidz2-1 sdh      one of several
Progress: bp zfs pool status POOL"
    )]
    Attach(PoolAttach),
    /// Swap a disk for a new one (the old one may already be gone); ZFS resilvers onto it
    #[command(
        after_help = "  bp zfs pool replace tank sdc sdh     sdc failed or is being retired; sdh takes its place
The old disk leaves the pool when the resilver finishes (bp zfs pool status POOL).
After every disk of a vdev is bigger: bp zfs pool expand POOL"
    )]
    Replace {
        /// Pool (left out: picked from a list)
        pool: Option<String>,
        /// The disk to replace: sdc, a by-id name, or the GUID zpool shows for a missing
        /// disk (left out: picked)
        old: Option<String>,
        /// The new disk (left out: picked from the free disks)
        new: Option<String>,
        /// Wipe old signatures on the new disk, and pass -f to zpool
        #[arg(long)]
        force: bool,
    },
    /// Use the full size of bigger disks (after replacing every disk of a vdev)
    Expand { pool: Option<String> },
    /// Take a disk offline (zpool offline): the pool runs without it, degraded,
    /// until `online`. ZFS refuses when that would leave no copy of some data
    Offline {
        pool: Option<String>,
        /// The disk: sdc, a by-id name or the path zpool shows (left out: picked)
        disk: Option<String>,
    },
    /// Bring an offline disk back (zpool online); ZFS resilvers what it missed
    Online {
        pool: Option<String>,
        disk: Option<String>,
    },
    /// One line per pool: size, use, health, layout (like `zpool list`)
    Ls { pool: Option<String> },
    /// Full detail: vdevs, errors, scrub (`zpool status -v`), or the pool as JSON
    Status { pool: Option<String> },
}

#[derive(Args)]
pub struct PoolCreate {
    /// Pool name (left out: asked)
    pub pool: Option<String>,
    /// Layout and devices (left out: picked from lists)
    pub layout: Vec<String>,
    /// Pool property (repeatable), e.g. `-o ashift=13`. bp's default: ashift=12
    #[arg(short = 'o', value_name = "PROP=VALUE")]
    pub pool_props: Vec<String>,
    /// Root dataset property (repeatable). bp's defaults: compression=lz4, xattr=sa,
    /// acltype=posixacl, relatime=on
    #[arg(short = 'O', value_name = "PROP=VALUE")]
    pub fs_props: Vec<String>,
    /// Where to mount the pool's root dataset (default /POOL)
    #[arg(short, long)]
    pub mountpoint: Option<String>,
    /// Wipe old signatures on the devices (never touches devices in use)
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct PoolAdd {
    /// Pool (left out: picked from a list)
    pub pool: Option<String>,
    /// Layout and devices (left out: picked from lists)
    pub layout: Vec<String>,
    /// Wipe old signatures, and pass -f to zpool (for a replication level that
    /// doesn't match the pool's)
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct PoolAttach {
    /// Pool (left out: picked from a list)
    pub pool: Option<String>,
    /// [VDEV] DISK: the vdev to grow (left out when there is only one) and the new disk
    #[arg(num_args = 0..=2, value_name = "VDEV DISK")]
    pub targets: Vec<String>,
    /// Wipe old signatures on the disk, and pass -f to zpool
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand)]
pub enum DatasetCmd {
    /// Create a dataset (a volume is `bp zfs volume create`)
    Create(DatasetCreate),
    /// Destroy a dataset (with -r, its children and snapshots too)
    Destroy {
        dataset: Option<String>,
        /// Also destroy its children and snapshots (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
    },
    /// Mount a dataset at its mountpoint (zfs mount)
    Mount { dataset: Option<String> },
    /// Unmount a dataset (zfs unmount); it mounts again at boot unless canmount=noauto
    Unmount { dataset: Option<String> },
    /// Set properties: `bp zfs dataset set tank/media compression=zstd recordsize=1M`
    Set {
        dataset: Option<String>,
        #[arg(value_name = "PROP=VALUE")]
        props: Vec<String>,
    },
    /// Show properties (all, or the ones named)
    Get {
        dataset: Option<String>,
        props: Vec<String>,
    },
    /// List datasets (all, or under one dataset)
    Ls { dataset: Option<String> },
    /// Make a writable dataset from a snapshot: `bp zfs dataset clone tank/media@bp-daily-... tank/media-old`
    Clone(DatasetClone),
    /// Make a clone independent: its origin's older snapshots move to it, and the
    /// origin becomes the dependent one (so it can be destroyed or renamed)
    Promote { clone: Option<String> },
}

#[derive(Args)]
pub struct DatasetClone {
    /// The snapshot, as DATASET@NAME (left out: picked from lists)
    pub snapshot: Option<String>,
    /// The new dataset, same pool (left out: asked)
    pub dataset: Option<String>,
    /// Property (repeatable), e.g. `-o readonly=on`. Overrides bp's defaults below
    #[arg(short = 'o', value_name = "PROP=VALUE")]
    pub props: Vec<String>,
    /// Mount the clone now (at PATH, or where it would inherit). Without it the clone
    /// is made with canmount=noauto and stays unmounted
    #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
    pub mount: Option<String>,
    /// Keep NFS/SMB sharing inherited from the parent. Without it the clone gets
    /// sharenfs=off and sharesmb=off
    #[arg(long)]
    pub share: bool,
}

#[derive(Args)]
pub struct DatasetCreate {
    /// POOL/NAME (left out: parent picked, name asked)
    pub dataset: Option<String>,
    /// Property (repeatable), e.g. `-o recordsize=1M`
    #[arg(short = 'o', value_name = "PROP=VALUE")]
    pub props: Vec<String>,
    /// Mount point (sets the mountpoint property)
    #[arg(short, long)]
    pub mountpoint: Option<String>,
    #[arg(skip)]
    pub volume: Option<String>,
    #[arg(skip)]
    pub sparse: bool,
}

pub fn run(c: &Ctx, cmd: &ZfsCmd) -> Result<u8, String> {
    c.require("zpool")?;
    match cmd {
        ZfsCmd::Ls => {
            let m = c.machine();
            let pools: Vec<&Array> = zfs_arrays(&m).collect();
            let (dj, dt) = datasets(c, None)?;
            let (vj, vt) = volumes(c, None)?;
            if c.json() {
                print_json(json!({"version": JSON_VERSION,
                    "pools": pools.iter().map(|a| pool_json(a)).collect::<Vec<_>>(),
                    "datasets": dj, "volumes": vj}));
            } else {
                println!("POOLS");
                print!("{}", crate::render::indent(&pool_table(&pools)));
                println!("\n\nDATASETS");
                print!("{}", crate::render::indent(&dt));
                if !vj.is_empty() {
                    println!("\n\nVOLUMES");
                    print!("{}", crate::render::indent(&vt));
                }
            }
            Ok(0)
        }
        ZfsCmd::Pool(p) => match p {
            PoolCmd::Create(a) => {
                let m = c.machine();
                let a = &fill_create(c, &m, a)?;
                let name = a.pool.clone().unwrap_or_default();
                c.execute_and_show(&plan_create(c, &m, a)?, Backend::Zfs, &name)
            }
            PoolCmd::Destroy {
                pool,
                recursive,
                keep_labels,
            } => {
                let m = c.machine();
                let mut f = Fill::new(c);
                let pool = pick_pool(&mut f, &m, pool)?;
                f.done();
                c.execute(&plan_destroy(c, &m, &pool, *recursive, *keep_labels)?)
            }
            PoolCmd::Export { pool } => {
                let m = c.machine();
                let mut f = Fill::new(c);
                let pool = &pick_pool(&mut f, &m, pool)?;
                f.done();
                c.execute(&match find_pool(&m, pool) {
                    Some(_) => {
                        let mut p = Plan::new(format!("export zfs pool {pool}"));
                        p.run(&["zpool", "export", pool]);
                        p
                    }
                    None => Plan::unchanged(format!("export zfs pool {pool} (not imported)")),
                })
            }
            PoolCmd::Import { pool: None } => {
                // Read-only: what could be imported.
                let out =
                    c.host
                        .run_root(&["zpool", "import", "-d", "/dev/disk/by-id", "-d", "/dev"]);
                let text = out
                    .map(|o| format!("{}{}", o.stdout, o.stderr))
                    .unwrap_or_default();
                if c.json() {
                    print_json(json!({"version": JSON_VERSION, "importable": importable(&text)}));
                } else {
                    print!("{text}");
                }
                Ok(0)
            }
            PoolCmd::Import { pool: Some(pool) } => {
                let m = c.machine();
                c.execute(&match find_pool(&m, pool) {
                    Some(_) => {
                        Plan::unchanged(format!("import zfs pool {pool} (already imported)"))
                    }
                    None => {
                        let mut p = Plan::new(format!("import zfs pool {pool}"));
                        p.run(&[
                            "zpool",
                            "import",
                            "-d",
                            "/dev/disk/by-id",
                            "-d",
                            "/dev",
                            pool,
                        ]);
                        p
                    }
                })
            }
            PoolCmd::Add(a) => {
                let m = c.machine();
                let a = &fill_add(c, &m, a)?;
                let name = a.pool.clone().unwrap_or_default();
                c.execute_and_show(&plan_add(c, &m, a)?, Backend::Zfs, &name)
            }
            PoolCmd::Replace {
                pool,
                old,
                new,
                force,
            } => {
                let m = c.machine();
                let mut f = Fill::new(c);
                let pool = pick_pool(&mut f, &m, pool)?;
                let arr = find_pool(&m, &pool).ok_or_else(|| no_pool(&pool))?;
                let rows = replaceable(&arr.disks)
                    .iter()
                    .map(|(v, l)| vec![leaf_label(l), l.state.clone(), v.clone()])
                    .collect();
                let old = f.pick(
                    old,
                    "disk",
                    &format!("disks of {pool}"),
                    ask::rows(rows),
                    None,
                )?;
                let new = f.pick(new, "disk", "new disk", ask::free_disks(&m), None)?;
                f.done();
                c.execute_and_show(
                    &plan_replace(c, &m, &pool, &old, &new, *force)?,
                    Backend::Zfs,
                    &pool,
                )
            }
            PoolCmd::Offline { pool, disk } | PoolCmd::Online { pool, disk } => {
                let online = matches!(p, PoolCmd::Online { .. });
                let m = c.machine();
                let mut f = Fill::new(c);
                let pool = pick_pool(&mut f, &m, pool)?;
                let arr = find_pool(&m, &pool).ok_or_else(|| no_pool(&pool))?;
                let mut ms = vec![];
                arr.disks.iter().for_each(|n| leaves(n, &mut ms));
                let items = ask::rows(
                    ms.iter()
                        .map(|l| vec![leaf_label(l), l.state.clone(), l.name.clone()])
                        .collect(),
                );
                let disk = f.pick(disk, "disk", &format!("disks of {pool}"), items, None)?;
                f.done();
                c.execute_and_show(
                    &plan_online(&pool, &ms, &disk, online)?,
                    Backend::Zfs,
                    &pool,
                )
            }
            PoolCmd::Expand { pool } => {
                let m = c.machine();
                let mut f = Fill::new(c);
                let pool = pick_pool(&mut f, &m, pool)?;
                f.done();
                c.execute_and_show(&plan_expand(c, &m, &pool)?, Backend::Zfs, &pool)
            }
            PoolCmd::Attach(a) => {
                let m = c.machine();
                let (pool, vdev, disk) = fill_attach(c, &m, a)?;
                c.execute_and_show(
                    &plan_attach(c, &m, &pool, &vdev, &disk, a.force)?,
                    Backend::Zfs,
                    &pool,
                )
            }
            PoolCmd::Ls { pool } => {
                let m = c.machine();
                let pools: Vec<&Array> = match pool {
                    Some(n) => vec![find_pool(&m, n).ok_or_else(|| no_pool(n))?],
                    None => zfs_arrays(&m).collect(),
                };
                if c.json() {
                    let v: Vec<_> = pools.iter().map(|a| pool_json(a)).collect();
                    print_json(json!({"version": JSON_VERSION, "pools": v}));
                } else {
                    print!("{}", pool_table(&pools));
                }
                Ok(0)
            }
            PoolCmd::Status { pool } => {
                if c.json() {
                    let m = c.machine();
                    let pools: Vec<&Array> = match pool {
                        Some(n) => vec![find_pool(&m, n).ok_or_else(|| no_pool(n))?],
                        None => zfs_arrays(&m).collect(),
                    };
                    print_json(json!({"version": JSON_VERSION, "pools": pools}));
                } else {
                    let mut argv = vec!["zpool", "status", "-v"];
                    argv.extend(pool.as_deref());
                    print!("{}", c.read(&argv)?);
                }
                Ok(0)
            }
        },
        ZfsCmd::Dataset(d) => match d {
            DatasetCmd::Create(a) => {
                let mut f = Fill::new(c);
                let dataset = match &a.dataset {
                    Some(d) => d.clone(),
                    None => {
                        let parent = f.pick_raw(
                            "dataset",
                            "create under (parent)",
                            &dataset_items(c, "filesystem")?,
                        )?;
                        let name = f.text_raw("name", &format!("Name under {parent}/"), None)?;
                        let d = format!("{parent}/{name}");
                        f.add_word(&d);
                        d
                    }
                };
                f.done();
                let a = DatasetCreate {
                    dataset: Some(dataset),
                    props: a.props.clone(),
                    volume: a.volume.clone(),
                    sparse: a.sparse,
                    mountpoint: a.mountpoint.clone(),
                };
                c.execute(&plan_dataset_create(c, &c.machine(), &a)?)
            }
            DatasetCmd::Destroy { dataset, recursive } => {
                let mut f = Fill::new(c);
                let dataset = pick_dataset(&mut f, c, dataset, "filesystem")?;
                f.done();
                if zfs_type(c, &dataset).as_deref() == Some("volume") {
                    return Err(format!(
                        "{dataset} is a volume; use bp zfs volume destroy {dataset}"
                    ));
                }
                c.execute(&plan_dataset_destroy(c, &dataset, *recursive)?)
            }
            DatasetCmd::Set { dataset, props } => {
                let mut f = Fill::new(c);
                let dataset = pick_dataset(&mut f, c, dataset, "filesystem")?;
                let props = if props.is_empty() {
                    let line = f.text_raw(
                        "properties",
                        "Properties to set (PROP=VALUE, separated by spaces)",
                        None,
                    )?;
                    let v: Vec<String> = line.split_whitespace().map(String::from).collect();
                    v.iter().for_each(|w| f.add_word(w));
                    v
                } else {
                    props.clone()
                };
                f.done();
                c.execute(&plan_set(c, &dataset, &parse_props(&props)?)?)
            }
            DatasetCmd::Get { dataset, props } => {
                let mut f = Fill::new(c);
                let dataset = &pick_dataset(&mut f, c, dataset, "filesystem")?;
                f.done();
                let rows = get_props(c, dataset, props)?;
                if c.json() {
                    let v: Vec<_> = rows
                        .iter()
                        .map(|(p, v, s)| json!({"property": p, "value": v, "source": s}))
                        .collect();
                    print_json(
                        json!({"version": JSON_VERSION, "dataset": dataset, "properties": v}),
                    );
                } else {
                    let mut t = vec![vec!["PROPERTY".into(), "VALUE".into(), "SOURCE".into()]];
                    t.extend(rows.into_iter().map(|(a, b, c)| vec![a, b, c]));
                    print!("{}", crate::render::table(&t));
                }
                Ok(0)
            }
            DatasetCmd::Clone(a) => {
                let mut f = Fill::new(c);
                let snapshot = match &a.snapshot {
                    Some(s) => s.clone(),
                    None => {
                        let ds = f.pick_raw(
                            "dataset",
                            "clone a snapshot of",
                            &dataset_items(c, "filesystem")?,
                        )?;
                        let snaps: Vec<Item> = c
                            .read(&[
                                "zfs", "list", "-H", "-o", "name", "-t", "snapshot", "-S",
                                "creation", "-d", "1", &ds,
                            ])?
                            .lines()
                            .filter_map(|l| l.trim().split_once('@').map(|(_, n)| n.to_string()))
                            .map(Item::plain)
                            .collect();
                        let n = f.pick_raw(
                            "snapshot",
                            &format!("snapshots of {ds}, newest first"),
                            &snaps,
                        )?;
                        let s = format!("{ds}@{n}");
                        f.add_word(&s);
                        s
                    }
                };
                let def = default_clone(&snapshot);
                let dataset = f.text(
                    &a.dataset,
                    "new dataset",
                    "Name of the clone",
                    Some(&def),
                    None,
                )?;
                f.done();
                let a = DatasetClone {
                    snapshot: Some(snapshot),
                    dataset: Some(dataset),
                    props: a.props.clone(),
                    mount: a.mount.clone(),
                    share: a.share,
                };
                c.execute(&plan_clone(c, &a)?)
            }
            DatasetCmd::Promote { clone } => {
                let mut f = Fill::new(c);
                let clones: Vec<Item> = c
                    .read(&[
                        "zfs",
                        "list",
                        "-H",
                        "-o",
                        "name,origin",
                        "-t",
                        "filesystem,volume",
                    ])?
                    .lines()
                    .filter_map(|l| l.split_once('\t'))
                    .filter(|(_, o)| o.trim() != "-")
                    .map(|(n, o)| Item {
                        value: n.to_string(),
                        label: format!("{n}  (from {})", o.trim()),
                    })
                    .collect();
                let clone = f.pick(clone, "clone", "clones", clones, None)?;
                f.done();
                c.execute(&plan_promote(c, &clone)?)
            }
            DatasetCmd::Mount { dataset } | DatasetCmd::Unmount { dataset } => {
                let mount = matches!(d, DatasetCmd::Mount { .. });
                let mut f = Fill::new(c);
                let ds = pick_dataset(&mut f, c, dataset, "filesystem")?;
                f.done();
                c.execute(&plan_mount(c, &ds, mount)?)
            }
            DatasetCmd::Ls { dataset } => {
                let (j, t) = datasets(c, dataset.as_deref())?;
                if c.json() {
                    print_json(json!({"version": JSON_VERSION, "datasets": j}));
                } else {
                    print!("{t}");
                }
                Ok(0)
            }
        },
        ZfsCmd::Volume(v) => run_volume(c, v),
    }
}

/// Datasets and zvols (all, or under one dataset): JSON entries and a text table.
fn datasets(c: &Ctx, under: Option<&str>) -> Result<(Vec<serde_json::Value>, String), String> {
    let mut argv = vec![
        "zfs",
        "list",
        "-Hp",
        "-t",
        "filesystem",
        "-o",
        "name,type,used,avail,refer,mountpoint",
    ];
    if let Some(d) = under {
        argv.extend(["-r", d]);
    }
    let out = c.read(&argv)?;
    let rows: Vec<Vec<&str>> = out
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|r| r.len() == 6)
        .collect();
    let json = rows
        .iter()
        .map(|r| {
            json!({"name": r[0], "type": r[1], "used": r[2].parse::<u64>().ok(),
                   "avail": r[3].parse::<u64>().ok(), "refer": r[4].parse::<u64>().ok(),
                   "mountpoint": (r[5] != "-" && r[5] != "none").then_some(r[5])})
        })
        .collect();
    let sz = |s: &str| {
        s.parse()
            .map(crate::render::size)
            .unwrap_or_else(|_| s.into())
    };
    let mut t = vec![
        ["NAME", "TYPE", "USED", "AVAIL", "REFER", "MOUNTPOINT"]
            .map(String::from)
            .to_vec(),
    ];
    for r in &rows {
        t.push(vec![
            r[0].into(),
            r[1].into(),
            sz(r[2]),
            sz(r[3]),
            sz(r[4]),
            r[5].into(),
        ]);
    }
    Ok((json, crate::render::table(&t)))
}

fn pool_json(a: &Array) -> serde_json::Value {
    json!({"name": a.name, "size": a.size, "used": a.used,
           "free": a.size.zip(a.used).map(|(s, u)| s.saturating_sub(u)),
           "fragmentation": a.fragmentation, "health": a.health.as_str(),
           "layout": a.layout, "mountpoint": a.mountpoint})
}

/// `bp zfs pool ls`: one line per pool.
pub fn pool_table(pools: &[&Array]) -> String {
    use crate::render::size;
    let opt = |v: Option<u64>| v.map(size).unwrap_or_else(|| "-".into());
    let mut t = vec![
        [
            "NAME", "SIZE", "USED", "FREE", "CAP", "FRAG", "HEALTH", "LAYOUT",
        ]
        .map(String::from)
        .to_vec(),
    ];
    for a in pools {
        let free = a.size.zip(a.used).map(|(s, u)| s.saturating_sub(u));
        let cap = match (a.size, a.used) {
            (Some(s), Some(u)) if s > 0 => format!("{}%", u * 100 / s),
            _ => "-".into(),
        };
        let health = match a.health {
            crate::model::Health::Ok => "ok".to_string(),
            h => h.as_str().to_uppercase(),
        };
        t.push(vec![
            a.name.clone(),
            opt(a.size),
            opt(a.used),
            opt(free),
            cap,
            a.fragmentation
                .map(|f| format!("{f}%"))
                .unwrap_or_else(|| "-".into()),
            health,
            a.layout.clone(),
        ]);
    }
    crate::render::table(&t)
}

/// The pool as given, or picked from the imported pools.
fn pick_pool(f: &mut Fill, m: &Machine, given: &Option<String>) -> Result<String, String> {
    let rows: Vec<Vec<String>> = zfs_arrays(m)
        .map(|a| {
            vec![
                a.name.clone(),
                a.layout.clone(),
                a.health.as_str().to_string(),
                a.size
                    .map(crate::render::size)
                    .unwrap_or_else(|| "-".into()),
            ]
        })
        .collect();
    f.pick(given, "pool", "zfs pools", ask::rows(rows), None)
}

/// Datasets of the given types (`filesystem`, `filesystem,volume`), for picking.
fn dataset_items(c: &Ctx, types: &str) -> Result<Vec<Item>, String> {
    Ok(c.read(&["zfs", "list", "-H", "-o", "name", "-t", types])?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| Item::plain(l.trim()))
        .collect())
}

fn pick_dataset(
    f: &mut Fill,
    c: &Ctx,
    given: &Option<String>,
    types: &str,
) -> Result<String, String> {
    match given {
        Some(g) => Ok(g.clone()),
        None => f.pick(given, "dataset", "datasets", dataset_items(c, types)?, None),
    }
}

/// `tank/media@blockplane-zfs-manual-STAMP` -> `tank/media-clone-manual-STAMP`.
fn default_clone(snapshot: &str) -> String {
    let (ds, snap) = snapshot.split_once('@').unwrap_or((snapshot, ""));
    let short = ["blockplane-zfs-", "bp-zfs-", "bp-"]
        .iter()
        .find_map(|p| snap.strip_prefix(p))
        .unwrap_or(snap);
    format!("{ds}-clone-{short}")
}

/// A zpool layout asked step by step: kind, then its disks.
fn ask_layout(
    f: &mut Fill,
    m: &Machine,
    kinds: &[(&str, &str, usize)],
) -> Result<Vec<String>, String> {
    let items = ask::rows(
        kinds
            .iter()
            .map(|(k, d, _)| vec![k.to_string(), d.to_string()])
            .collect(),
    );
    let kind = f.pick_raw("layout", "layout", &items)?;
    let (word, min) = kinds
        .iter()
        .find(|(k, _, _)| *k == kind)
        .map(|(k, _, n)| (*k, *n))
        .unwrap_or(("stripe", 1));
    let mut layout = vec![];
    if word != "stripe" {
        f.add_word(word);
        layout.push(word.to_string());
    }
    let title = format!("free disks for {word} (at least {min})");
    layout.extend(f.pick_many(&[], "disks", &title, ask::free_disks(m), min)?);
    Ok(layout)
}

const CREATE_KINDS: &[(&str, &str, usize)] = &[
    ("mirror", "every disk a copy, 2+ disks", 2),
    ("raidz1", "single parity, 2+ disks", 2),
    ("raidz2", "double parity, 3+ disks", 3),
    ("raidz3", "triple parity, 4+ disks", 4),
    ("stripe", "no redundancy, 1+ disks", 1),
];

fn fill_create(c: &Ctx, m: &Machine, a: &PoolCreate) -> Result<PoolCreate, String> {
    let mut f = Fill::new(c);
    let pool = f.text(
        &a.pool,
        "pool name",
        "Name of the new pool",
        Some("tank"),
        None,
    )?;
    let layout = if a.layout.is_empty() {
        ask_layout(&mut f, m, CREATE_KINDS)?
    } else {
        a.layout.clone()
    };
    f.done();
    Ok(PoolCreate {
        pool: Some(pool),
        layout,
        pool_props: a.pool_props.clone(),
        fs_props: a.fs_props.clone(),
        mountpoint: a.mountpoint.clone(),
        force: a.force,
    })
}

fn fill_add(c: &Ctx, m: &Machine, a: &PoolAdd) -> Result<PoolAdd, String> {
    let mut f = Fill::new(c);
    let pool = pick_pool(&mut f, m, &a.pool)?;
    let layout = if a.layout.is_empty() {
        let mut kinds = CREATE_KINDS.to_vec();
        kinds.extend([
            ("spare", "hot spare", 1),
            ("log", "separate intent log (SLOG)", 1),
            ("cache", "read cache (L2ARC)", 1),
        ]);
        ask_layout(&mut f, m, &kinds)?
    } else {
        a.layout.clone()
    };
    f.done();
    Ok(PoolAdd {
        pool: Some(pool),
        layout,
        force: a.force,
    })
}

fn zfs_arrays(m: &Machine) -> impl Iterator<Item = &Array> {
    m.inv
        .arrays
        .iter()
        .filter(|a| a.backends.first() == Some(&Backend::Zfs))
}

fn find_pool<'a>(m: &'a Machine, name: &str) -> Option<&'a Array> {
    zfs_arrays(m).find(|a| a.name == name)
}

fn no_pool(n: &str) -> String {
    format!("no imported zfs pool {n}; see `bp ls` or `bp zfs pool import`")
}

/// Keywords that start a vdev group in a zpool layout.
fn group_word(w: &str) -> Option<&'static str> {
    Some(match w {
        "mirror" => "mirror",
        "raidz" | "raidz1" => "raidz1",
        "raidz2" => "raidz2",
        "raidz3" => "raidz3",
        "log" => "log",
        "cache" => "cache",
        "spare" => "spare",
        "special" => "special",
        "dedup" => "dedup",
        _ if w.starts_with("draid") => return Some("draid"),
        _ => return None,
    })
}

/// A parsed layout: groups of (keyword, devices); keyword "" is a plain stripe.
#[derive(Debug, PartialEq)]
struct Group {
    word: String,
    devs: Vec<String>,
}

fn parse_layout(args: &[String]) -> Result<Vec<Group>, String> {
    let mut groups: Vec<Group> = vec![];
    let mut class: Option<String> = None; // log / special / dedup: next vdevs belong to it
    for a in args {
        match group_word(a) {
            Some(w @ ("log" | "special" | "dedup")) => {
                class = Some(w.to_string());
                groups.push(Group {
                    word: w.to_string(),
                    devs: vec![],
                });
            }
            Some(w @ ("cache" | "spare")) => {
                class = None;
                groups.push(Group {
                    word: w.to_string(),
                    devs: vec![],
                });
            }
            Some(_) => {
                let word = match &class {
                    Some(c) => format!("{c} {a}"),
                    None => a.to_string(),
                };
                if groups.last().is_some_and(|g| {
                    class.as_ref().is_some_and(|c| &g.word == c) && g.devs.is_empty()
                }) {
                    groups.last_mut().unwrap().word = word;
                } else {
                    groups.push(Group { word, devs: vec![] });
                }
            }
            None => match groups.last_mut() {
                Some(g) => g.devs.push(a.clone()),
                None => groups.push(Group {
                    word: String::new(),
                    devs: vec![a.clone()],
                }),
            },
        }
    }
    for g in &groups {
        let kind = g.word.rsplit(' ').next().unwrap_or("");
        let min = match kind {
            "mirror" => 2,
            "raidz1" | "raidz" => 2,
            "raidz2" => 3,
            "raidz3" => 4,
            _ => 1,
        };
        if g.devs.len() < min {
            let name = if g.word.is_empty() { "stripe" } else { &g.word };
            return Err(format!("{name} needs at least {min} device(s)"));
        }
    }
    if groups.is_empty() {
        return Err("no devices given".into());
    }
    Ok(groups)
}

/// The data part of a layout in words: `mirror, 2 disks`, `2 x raidz2, 12 disks`.
fn describe(groups: &[Group]) -> String {
    let data: Vec<&Group> = groups
        .iter()
        .filter(|g| {
            !g.word.contains(' ')
                && !matches!(
                    g.word.as_str(),
                    "log" | "cache" | "spare" | "special" | "dedup"
                )
        })
        .collect();
    let n: usize = data.iter().map(|g| g.devs.len()).sum();
    let kinds: Vec<&str> = data
        .iter()
        .map(|g| {
            if g.word.is_empty() {
                "stripe"
            } else {
                g.word.as_str()
            }
        })
        .collect();
    let kind = match kinds.as_slice() {
        [] => "no data vdevs".to_string(),
        [k] => k.to_string(),
        [k, rest @ ..] if rest.iter().all(|x| x == k) => format!("{} x {k}", kinds.len()),
        _ => kinds.join(" + "),
    };
    format!("{kind}, {n} disk{}", if n == 1 { "" } else { "s" })
}

/// Check the layout's devices and build the zpool arguments with stable paths.
fn layout_args(
    c: &Ctx,
    m: &Machine,
    groups: &[Group],
    force: bool,
    plan: &mut Plan,
) -> Result<Vec<String>, String> {
    let all: Vec<String> = groups.iter().flat_map(|g| g.devs.clone()).collect();
    let checked = safety::check_new(m, c.host, &all, force)?;
    plan.warnings.extend(checked.warnings.iter().cloned());
    for w in &checked.wipe {
        plan.run(&["wipefs", "-a", w]);
    }
    let mut args = vec![];
    let mut i = 0;
    for g in groups {
        args.extend(g.word.split_whitespace().map(String::from));
        for _ in &g.devs {
            args.push(checked.devices[i].path.clone());
            i += 1;
        }
    }
    if groups.iter().any(|g| g.word.is_empty()) {
        plan.warn("a plain stripe has no redundancy: one failed disk loses the pool");
    }
    Ok(args)
}

fn merge_props(
    defaults: &[(&str, &str)],
    given: &[String],
) -> Result<Vec<(String, String)>, String> {
    let given = parse_props(given)?;
    let mut out: Vec<(String, String)> = defaults
        .iter()
        .filter(|(k, _)| !given.iter().any(|(g, _)| g == k))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    out.extend(given);
    Ok(out)
}

const POOL_DEFAULTS: &[(&str, &str)] = &[("ashift", "12")];
const FS_DEFAULTS: &[(&str, &str)] = &[
    ("compression", "lz4"),
    ("xattr", "sa"),
    ("acltype", "posixacl"),
    ("relatime", "on"),
];

fn plan_create(c: &Ctx, m: &Machine, a: &PoolCreate) -> Result<Plan, String> {
    let name = a.pool.as_deref().ok_or("no pool name given")?;
    let groups = parse_layout(&a.layout)?;
    let layout = describe(&groups);
    if let Some(mp) = &a.mountpoint {
        super::check_mountpoint(mp)?;
    }
    if let Some(existing) = find_pool(m, name) {
        // Idempotent: the same disks means nothing to do.
        let want: Vec<String> = groups
            .iter()
            .flat_map(|g| &g.devs)
            .filter_map(|d| safety::resolve(m, c.host, d).ok())
            .map(|d| base_disk(m, &d.kname))
            .collect();
        let mut have = member_disks(existing);
        let mut want_sorted = want.clone();
        have.sort();
        want_sorted.sort();
        if have == want_sorted {
            return Ok(Plan::unchanged(format!(
                "create zfs pool {} ({layout})",
                name
            )));
        }
        return Err(format!(
            "zfs pool {} already exists with other disks ({})",
            name,
            have.join(", ")
        ));
    }
    let mut p = Plan::new(format!("create zfs pool {} ({layout})", name));
    let devs = layout_args(c, m, &groups, a.force, &mut p)?;
    let mut argv: Vec<String> = vec!["zpool".into(), "create".into()];
    for (k, v) in merge_props(POOL_DEFAULTS, &a.pool_props)? {
        argv.extend(["-o".into(), format!("{k}={v}")]);
    }
    for (k, v) in merge_props(FS_DEFAULTS, &a.fs_props)? {
        argv.extend(["-O".into(), format!("{k}={v}")]);
    }
    if let Some(mp) = &a.mountpoint {
        argv.extend(["-m".into(), mp.clone()]);
    }
    argv.push(name.to_string());
    argv.extend(devs);
    p.run(&argv);
    p.destroys = groups
        .iter()
        .flat_map(|g| &g.devs)
        .map(|d| format!("everything on {d}"))
        .collect();
    p.confirm_word = Some(name.to_string());
    Ok(p)
}

fn plan_add(c: &Ctx, m: &Machine, a: &PoolAdd) -> Result<Plan, String> {
    let name = a.pool.as_deref().ok_or("no pool given")?;
    let pool = find_pool(m, name).ok_or_else(|| no_pool(name))?;
    let groups = parse_layout(&a.layout)?;
    let stripe = groups.iter().any(|g| g.word.is_empty());
    if stripe && (pool.layout.contains("raidz") || pool.layout.contains("mirror")) {
        return Err(format!(
            "a single disk added to {name} ({}) would have no redundancy, and the whole pool \
             would depend on it.\n  To widen a raidz or add a mirror copy: bp zfs pool attach {name} \
             [VDEV] DISK\n  To add redundant space: bp zfs pool add {name} mirror|raidz2 DISKS...",
            pool.layout
        ));
    }
    let mut p = Plan::new(format!(
        "add {} to zfs pool {}",
        describe_add(&groups),
        pool.name
    ));
    let devs = layout_args(c, m, &groups, a.force, &mut p)?;
    let mut argv: Vec<String> = vec!["zpool".into(), "add".into()];
    if a.force {
        argv.push("-f".into());
    }
    argv.push(name.to_string());
    argv.extend(devs);
    // zpool's own dry run catches a replication level that doesn't match the pool.
    if p.steps.is_empty() {
        let mut n: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
        n.insert(2, "-n");
        if let Some(out) = c.host.run_root(&n) {
            if !out.ok {
                return Err(format!(
                    "zpool refuses: {}{}",
                    super::first_error(&out.stderr, &out.stdout),
                    if a.force { "" } else { " (--force passes -f)" }
                ));
            }
        }
    }
    p.run(&argv);
    p.warn("a top-level vdev can't always be removed again (never from a pool with raidz)");
    p.destroys = groups
        .iter()
        .flat_map(|g| &g.devs)
        .map(|d| format!("everything on {d}"))
        .collect();
    p.confirm_word = Some(name.to_string());
    Ok(p)
}

/// What a disk can be attached to: a raidz, a mirror, or a single-disk vdev.
#[derive(Debug, Clone, Copy, PartialEq)]
enum VdevKind {
    Raidz,
    Draid,
    Mirror,
    Single,
}

#[derive(Debug)]
struct Vdev {
    /// What `zpool status` calls it: `raidz2-0`, `mirror-1`, or the disk.
    name: String,
    kind: VdevKind,
    /// "" for data vdevs, else `special`, `dedup` or `logs`.
    class: String,
    leaves: Vec<crate::model::Member>,
}

impl Vdev {
    fn label(&self) -> String {
        match self.kind {
            VdevKind::Single => leaf_label(&self.leaves[0]),
            _ => self.name.clone(),
        }
    }

    /// The device `zpool attach` takes: the raidz vdev's name, or a leaf of the mirror.
    fn target(&self) -> String {
        match self.kind {
            VdevKind::Raidz | VdevKind::Draid => self.name.clone(),
            _ => self
                .leaves
                .iter()
                .find(|l| l.state == "online")
                .unwrap_or(&self.leaves[0])
                .name
                .clone(),
        }
    }

    fn what(&self) -> &'static str {
        match self.kind {
            VdevKind::Raidz => "raidz",
            VdevKind::Draid => "draid",
            VdevKind::Mirror => "mirror",
            VdevKind::Single => "single disk",
        }
    }
}

fn leaf_label(m: &crate::model::Member) -> String {
    m.disk
        .clone()
        .unwrap_or_else(|| m.name.rsplit('/').next().unwrap_or(&m.name).to_string())
}

/// `zpool offline|online POOL DEV` for the member named by `disk` (sdc, by-id, path).
fn plan_online(
    pool: &str,
    ms: &[crate::model::Member],
    disk: &str,
    online: bool,
) -> Result<Plan, String> {
    let short = disk.trim_start_matches("/dev/");
    let m = ms
        .iter()
        .find(|m| {
            m.name == disk
                || leaf_label(m) == short
                || m.disk.as_deref() == Some(short)
                || m.device.as_deref() == Some(short)
                || m.by_id.as_deref().is_some_and(|b| b.ends_with(short))
        })
        .ok_or_else(|| format!("{disk} isn't a disk of {pool}; see bp zfs pool status {pool}"))?;
    let label = leaf_label(m);
    let is_off = m.state.eq_ignore_ascii_case("offline");
    let (verb, word) = if online {
        ("online", "bring back")
    } else {
        ("offline", "take offline")
    };
    if is_off != online {
        return Ok(Plan::unchanged(format!(
            "{word} {label} in {pool} (already {})",
            if online { "online" } else { "offline" }
        )));
    }
    let mut p = Plan::new(format!("{word} {label} in zfs pool {pool}"));
    p.run(&["zpool", verb, pool, &m.name]);
    if !online {
        p.warnings.push(format!(
            "{pool} runs degraded without {label} until bp zfs pool online {pool} {label}"
        ));
    }
    Ok(p)
}

fn leaves(n: &DiskNode, out: &mut Vec<crate::model::Member>) {
    match n {
        DiskNode::Member(m) => out.push(m.clone()),
        DiskNode::Group { children, .. } => children.iter().for_each(|c| leaves(c, out)),
    }
}

fn to_vdev(n: &DiskNode, class: &str) -> Option<Vdev> {
    let (name, kind) = match n {
        DiskNode::Member(m) => (m.name.clone(), VdevKind::Single),
        DiskNode::Group { name, .. } => {
            let kind = if name.starts_with("raidz") {
                VdevKind::Raidz
            } else if name.starts_with("draid") {
                VdevKind::Draid
            } else if name.starts_with("mirror") {
                VdevKind::Mirror
            } else {
                return None;
            };
            (name.clone(), kind)
        }
    };
    let mut l = vec![];
    leaves(n, &mut l);
    Some(Vdev {
        name,
        kind,
        class: class.into(),
        leaves: l,
    })
}

/// The pool's vdevs a disk can be attached to: data vdevs, then special, dedup and log
/// vdevs (cache and spare devices have no redundancy to grow).
fn attachable(disks: &[DiskNode]) -> Vec<Vdev> {
    let mut out = vec![];
    for n in disks {
        match n {
            DiskNode::Group { name, children, .. }
                if matches!(name.as_str(), "special" | "dedup" | "logs") =>
            {
                out.extend(children.iter().filter_map(|c| to_vdev(c, name)));
            }
            DiskNode::Group { name, .. } if matches!(name.as_str(), "cache" | "spares") => {}
            _ => out.extend(to_vdev(n, "")),
        }
    }
    out
}

/// A vdev by its name, or by a disk in it (`sdb`, `/dev/sdb`, a by-id path).
fn find_vdev<'a>(vdevs: &'a [Vdev], given: &str) -> Option<&'a Vdev> {
    let g = given.strip_prefix("/dev/").unwrap_or(given);
    vdevs
        .iter()
        .find(|v| v.name == given || v.label() == g)
        .or_else(|| {
            vdevs.iter().find(|v| {
                v.leaves.iter().any(|l| {
                    l.name == given
                        || l.disk.as_deref() == Some(g)
                        || l.device.as_deref() == Some(g)
                        || l.name.rsplit('/').next() == Some(g)
                })
            })
        })
}

/// `bp zfs pool attach` with what was left out asked: pool, vdev, disk.
fn fill_attach(c: &Ctx, m: &Machine, a: &PoolAttach) -> Result<(String, String, String), String> {
    let mut f = Fill::new(c);
    let pool = pick_pool(&mut f, m, &a.pool)?;
    let arr = find_pool(m, &pool).ok_or_else(|| no_pool(&pool))?;
    let vdevs = attachable(&arr.disks);
    let (given_vdev, given_disk) = match a.targets.as_slice() {
        [d] => (None, Some(d.clone())),
        [v, d] => (Some(v.clone()), Some(d.clone())),
        _ => (None, None),
    };
    let data: Vec<&Vdev> = vdevs.iter().filter(|v| v.class.is_empty()).collect();
    let (vdev, shown) = match given_vdev {
        Some(v) => (v.clone(), Some(v)),
        None if data.len() == 1 => (data[0].label(), None),
        None => {
            let rows = vdevs
                .iter()
                .map(|v| {
                    vec![
                        v.label(),
                        if v.class.is_empty() {
                            v.what().to_string()
                        } else {
                            format!("{} ({})", v.what(), v.class)
                        },
                        v.leaves
                            .iter()
                            .map(leaf_label)
                            .collect::<Vec<_>>()
                            .join(" "),
                    ]
                })
                .collect();
            let v = f.pick_raw("vdev", &format!("vdevs of {pool}"), &ask::rows(rows))?;
            f.add_word(&v);
            (v.clone(), Some(v))
        }
    };
    let disk = match given_disk {
        Some(d) => d,
        None => {
            let d = f.pick_raw("disk", "disk to attach", &ask::free_disks(m))?;
            f.add_word(&d);
            d
        }
    };
    f.done_with(|_| {
        format!(
            "bp zfs pool attach {pool} {}{disk}{}",
            shown
                .as_deref()
                .map(|v| format!("{v} "))
                .unwrap_or_default(),
            if a.force { " --force" } else { "" }
        )
    });
    Ok((pool, vdev, disk))
}

fn plan_attach(
    c: &Ctx,
    m: &Machine,
    pool: &str,
    vdev: &str,
    disk: &str,
    force: bool,
) -> Result<Plan, String> {
    let arr = find_pool(m, pool).ok_or_else(|| no_pool(pool))?;
    let vdevs = attachable(&arr.disks);
    let v = find_vdev(&vdevs, vdev).ok_or_else(|| {
        format!(
            "{pool} has no vdev or disk {vdev}; its vdevs: {}",
            vdevs
                .iter()
                .map(|v| v.label())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    match v.kind {
        VdevKind::Draid => {
            return Err(format!(
                "a dRAID vdev can't be widened; add another one with bp zfs pool add {pool} draid..."
            ));
        }
        VdevKind::Raidz => raidz_expansion_ready(c, pool)?,
        _ => {}
    }
    let checked = safety::check_new(m, c.host, &[disk.to_string()], force)?;
    let d = &checked.devices[0];
    let smallest = v.leaves.iter().filter_map(|l| l.size).min();
    if let Some(min) = smallest {
        if d.size < min {
            return Err(format!(
                "{} ({}) is smaller than the disks in {} ({}): it must be at least as big",
                d.kname,
                crate::render::size(d.size),
                v.label(),
                crate::render::size(min)
            ));
        }
    }
    let mut p = Plan::new(match v.kind {
        VdevKind::Raidz => format!("widen {} of zfs pool {pool} with {}", v.name, d.kname),
        VdevKind::Mirror => format!(
            "add {} as another copy to {} of zfs pool {pool}",
            d.kname, v.name
        ),
        _ => format!("mirror {} with {} in zfs pool {pool}", v.label(), d.kname),
    });
    p.warnings.extend(checked.warnings.iter().cloned());
    if let Some(min) = smallest {
        if d.size > min + min / 10 {
            p.warn(format!(
                "only about {} of {} is used: the smallest disk in {} sets the size",
                crate::render::size(min),
                d.kname,
                v.label()
            ));
        }
    }
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let target = v.target();
    let mut argv = vec!["zpool", "attach"];
    if force {
        argv.push("-f");
    }
    argv.extend([pool, target.as_str(), d.path.as_str()]);
    p.run(&argv);
    p.notes.push(match v.kind {
        VdevKind::Raidz => format!(
            "the expansion runs in the background (hours on big disks; watch with \
             bp zfs pool status {pool}). Data written before keeps its old data-to-parity \
             ratio until it is rewritten, so free space shows a little less than a new vdev \
             of this width would"
        ),
        VdevKind::Mirror => format!(
            "a mirror copy adds redundancy, not space; the resilver runs in the background \
             (bp zfs pool status {pool})"
        ),
        _ => format!(
            "{} becomes a two-way mirror; the resilver runs in the background \
             (bp zfs pool status {pool})",
            v.label()
        ),
    });
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(pool.to_string());
    Ok(p)
}

/// Disks that can be replaced, with the vdev they are in: all but cache and spares.
fn replaceable(disks: &[DiskNode]) -> Vec<(String, crate::model::Member)> {
    let mut out = vec![];
    for n in disks {
        match n {
            DiskNode::Group { name, .. } if matches!(name.as_str(), "cache" | "spares") => {}
            DiskNode::Group { name, children, .. }
                if matches!(name.as_str(), "special" | "dedup" | "logs") =>
            {
                for c in children {
                    let mut l = vec![];
                    leaves(c, &mut l);
                    out.extend(
                        l.into_iter()
                            .map(|m| (format!("{} ({name})", node_name(c)), m)),
                    );
                }
            }
            _ => {
                let mut l = vec![];
                leaves(n, &mut l);
                out.extend(l.into_iter().map(|m| (node_name(n), m)));
            }
        }
    }
    out
}

fn node_name(n: &DiskNode) -> String {
    match n {
        DiskNode::Group { name, .. } => name.clone(),
        DiskNode::Member(_) => "single disk".into(),
    }
}

fn matches_leaf(l: &crate::model::Member, given: &str) -> bool {
    let g = given.strip_prefix("/dev/").unwrap_or(given);
    l.name == given
        || l.disk.as_deref() == Some(g)
        || l.device.as_deref() == Some(g)
        || l.name.rsplit('/').next() == Some(g)
}

fn plan_replace(
    c: &Ctx,
    m: &Machine,
    pool: &str,
    old: &str,
    new: &str,
    force: bool,
) -> Result<Plan, String> {
    let arr = find_pool(m, pool).ok_or_else(|| no_pool(pool))?;
    let all = replaceable(&arr.disks);
    let Some((vdev, leaf)) = all.iter().find(|(_, l)| matches_leaf(l, old)) else {
        return Err(format!(
            "{pool} has no disk {old}; its disks: {}",
            all.iter()
                .map(|(_, l)| leaf_label(l))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    };
    let checked = safety::check_new(m, c.host, &[new.to_string()], force)?;
    let d = &checked.devices[0];
    // The old disk's size, or (when it is gone) the smallest other disk of its vdev.
    let need = leaf.size.or_else(|| {
        all.iter()
            .filter(|(v, l)| v == vdev && l.size.is_some())
            .filter_map(|(_, l)| l.size)
            .min()
    });
    if let Some(need) = need {
        if d.size < need {
            return Err(format!(
                "{} ({}) is smaller than {} ({}): the new disk must be at least as big",
                d.kname,
                crate::render::size(d.size),
                leaf_label(leaf),
                crate::render::size(need)
            ));
        }
    }
    let mut p = Plan::new(format!(
        "replace {} ({}) with {} in zfs pool {pool}",
        leaf_label(leaf),
        leaf.state,
        d.kname
    ));
    p.warnings.extend(checked.warnings.iter().cloned());
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let mut argv = vec!["zpool", "replace"];
    if force {
        argv.push("-f");
    }
    argv.extend([pool, leaf.name.as_str(), d.path.as_str()]);
    p.run(&argv);
    if leaf.state == "online" && vdev == "single disk" {
        p.warn(format!(
            "{} has no redundancy: if it fails during the copy the pool is lost",
            leaf_label(leaf)
        ));
    }
    p.notes.push(format!(
        "ZFS resilvers onto {} in the background (bp zfs pool status {pool}); {} leaves the \
         pool when it finishes{}",
        d.kname,
        leaf_label(leaf),
        if leaf.state == "online" {
            ", and stays in use until then"
        } else {
            ""
        }
    ));
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(pool.to_string());
    Ok(p)
}

/// `zpool online -e` on every disk, when the pool has room to grow (EXPANDSZ).
fn plan_expand(c: &Ctx, m: &Machine, pool: &str) -> Result<Plan, String> {
    let arr = find_pool(m, pool).ok_or_else(|| no_pool(pool))?;
    let action = format!("grow zfs pool {pool} to the full size of its disks");
    let expandsz: u64 = c
        .read(&["zpool", "list", "-Hp", "-o", "expandsize", pool])?
        .trim()
        .parse()
        .unwrap_or(0);
    // EXPANDSZ only counts whole disks ZFS partitioned itself; for partitions and other
    // devices, compare each vdev's size with its disks' sizes.
    let listed = c
        .read(&["zpool", "list", "-v", "-Hp", "-o", "name,size", pool])
        .unwrap_or_default();
    let per_disk = room_per_disk(&parse_vdev_sizes(&listed), &attachable(&arr.disks));
    if expandsz == 0 && per_disk == 0 {
        let mut p = Plan::unchanged(format!("{action} (no disk has unused space)"));
        p.notes.push(
            "a vdev grows only once every disk in it is bigger; ZFS uses the smallest".into(),
        );
        return Ok(p);
    }
    let gain = if expandsz > 0 {
        format!("+{}", crate::render::size(expandsz))
    } else {
        format!("about +{} per disk", crate::render::size(per_disk))
    };
    let mut p = Plan::new(format!("{action} ({gain})"));
    for (_, l) in replaceable(&arr.disks) {
        if l.state == "online" {
            p.run(&["zpool", "online", "-e", pool, &l.name]);
        }
    }
    p.notes.push(format!(
        "to have this happen by itself after each swap: zpool set autoexpand=on {pool}"
    ));
    Ok(p)
}

/// Sizes from `zpool list -v -Hp -o name,size`, by short device or vdev name.
fn parse_vdev_sizes(text: &str) -> std::collections::HashMap<String, u64> {
    text.lines()
        .filter_map(|l| {
            // With -H, vdev rows are indented with leading tabs.
            let mut f = l.trim_start().split('\t');
            let name = f.next()?.trim();
            let size = f.next()?.trim().parse().ok()?;
            Some((name.rsplit('/').next()?.to_string(), size))
        })
        .collect()
}

/// The most any vdev could grow per disk: its smallest disk minus what each disk
/// gives it now. Small differences (labels, metaslab rounding) don't count.
fn room_per_disk(sizes: &std::collections::HashMap<String, u64>, vdevs: &[Vdev]) -> u64 {
    let short = |n: &str| n.rsplit('/').next().unwrap_or(n).to_string();
    vdevs
        .iter()
        .filter(|v| matches!(v.kind, VdevKind::Raidz | VdevKind::Mirror))
        .filter_map(|v| {
            let total = *sizes.get(&v.name)?;
            let n = v.leaves.len() as u64;
            let now = if v.kind == VdevKind::Raidz {
                total / n.max(1)
            } else {
                total
            };
            let min = v
                .leaves
                .iter()
                .filter_map(|l| sizes.get(&short(&l.name)))
                .min()?;
            let room = min.saturating_sub(now);
            (room > now / 20 + (64 << 20)).then_some(room)
        })
        .max()
        .unwrap_or(0)
}

/// Widening a raidz needs OpenZFS 2.3+ and the pool's raidz_expansion feature.
fn raidz_expansion_ready(c: &Ctx, pool: &str) -> Result<(), String> {
    let feature = c
        .host
        .run_root(&[
            "zpool",
            "get",
            "-H",
            "-o",
            "value",
            "feature@raidz_expansion",
            pool,
        ])
        .filter(|o| o.ok)
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    match feature.as_str() {
        "enabled" | "active" => Ok(()),
        "disabled" => Err(format!(
            "pool {pool} has the raidz_expansion feature turned off. `zpool upgrade {pool}` \
             turns on all new features (one way: older ZFS versions can't import the pool \
             after that), then run this again"
        )),
        _ => Err(format!(
            "widening a raidz needs OpenZFS 2.3 or newer, and this system's ZFS doesn't have \
             it. To grow the pool now, add a whole new vdev: bp zfs pool add {pool} raidz2 DISKS..."
        )),
    }
}

fn describe_add(groups: &[Group]) -> String {
    groups
        .iter()
        .map(|g| {
            let w = if g.word.is_empty() {
                "disk"
            } else {
                g.word.as_str()
            };
            format!("{w} {}", g.devs.join(" "))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn plan_destroy(
    c: &Ctx,
    m: &Machine,
    pool: &str,
    recursive: bool,
    keep_labels: bool,
) -> Result<Plan, String> {
    let Some(a) = find_pool(m, pool) else {
        return Ok(Plan::unchanged(format!(
            "destroy zfs pool {pool} (no such pool)"
        )));
    };
    let mut p = Plan::new(format!("destroy zfs pool {pool}"));
    p.destroys.push(format!(
        "pool {pool}{}",
        a.used
            .map(|u| format!(" ({} used)", crate::render::size(u)))
            .unwrap_or_default()
    ));
    let items: Vec<super::Content> = a
        .volumes
        .iter()
        .filter(|v| v.name != pool)
        .map(super::Content::of)
        .collect();
    super::guard_contents(c, &mut p, pool, &items, recursive)?;
    p.confirm_word = Some(pool.into());
    p.run(&["zpool", "destroy", pool]);
    if !keep_labels {
        clear_disks(c, m, a, &mut p);
    }
    Ok(p)
}

/// After `zpool destroy`: clear the ZFS labels on every member, and wipe the
/// partition table of disks that ZFS partitioned itself (one data partition plus
/// the small reserved partition 9), so the disks show as free again.
fn clear_disks(c: &Ctx, m: &Machine, a: &Array, p: &mut Plan) {
    let mut members: Vec<String> = vec![];
    fn walk(n: &DiskNode, out: &mut Vec<String>) {
        match n {
            DiskNode::Group { children, .. } => children.iter().for_each(|c| walk(c, out)),
            DiskNode::Member(mb) => out.extend(mb.device.clone()),
        }
    }
    a.disks.iter().for_each(|n| walk(n, &mut members));
    let mut whole: Vec<String> = vec![];
    for dev in &members {
        p.run(&["zpool", "labelclear", "-f", &format!("/dev/{dev}")]);
        let Some(d) = m.block.devs.get(dev) else {
            continue;
        };
        if !d.is_part() {
            continue;
        }
        let Some(disk) = d.parents.first().and_then(|k| m.block.devs.get(k)) else {
            continue;
        };
        let only_zfs = disk.children.iter().all(|ch| {
            members.contains(ch)
                || m.block
                    .devs
                    .get(ch)
                    .is_some_and(|x| x.is_part() && x.fstype.is_none() && x.size <= 64 << 20)
        });
        if only_zfs && !whole.contains(&disk.kname) {
            whole.push(disk.kname.clone());
        }
    }
    for k in whole {
        p.run(&["wipefs", "-a", &safety::stable_path(m, c.host, &k)]);
    }
}

/// The whole disk a device belongs to (`sda1` -> `sda`).
fn base_disk(m: &Machine, kname: &str) -> String {
    match m.block.devs.get(kname) {
        Some(d) if d.is_part() => d.parents.first().cloned().unwrap_or_else(|| kname.into()),
        _ => kname.into(),
    }
}

fn member_disks(a: &Array) -> Vec<String> {
    let mut out = vec![];
    fn walk(n: &DiskNode, out: &mut Vec<String>) {
        match n {
            DiskNode::Group { children, .. } => children.iter().for_each(|c| walk(c, out)),
            DiskNode::Member(m) => {
                if let Some(d) = m.disk.clone().or_else(|| m.device.clone()) {
                    out.push(d);
                }
            }
        }
    }
    a.disks.iter().for_each(|n| walk(n, &mut out));
    out
}

fn dataset_exists(c: &Ctx, name: &str) -> bool {
    c.host
        .run(&["zfs", "list", "-H", "-o", "name", name])
        .is_some_and(|o| o.ok)
}

fn get_props(
    c: &Ctx,
    dataset: &str,
    props: &[String],
) -> Result<Vec<(String, String, String)>, String> {
    let list = if props.is_empty() {
        "all".to_string()
    } else {
        props.join(",")
    };
    let out = c.read(&[
        "zfs",
        "get",
        "-Hp",
        "-o",
        "property,value,source",
        &list,
        dataset,
    ])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            (f.len() == 3).then(|| (f[0].to_string(), f[1].to_string(), f[2].to_string()))
        })
        .collect())
}

/// Volumes (all, or under one dataset): JSON entries and a text table.
fn volumes(c: &Ctx, under: Option<&str>) -> Result<(Vec<serde_json::Value>, String), String> {
    let mut argv = vec![
        "zfs",
        "list",
        "-Hp",
        "-t",
        "volume",
        "-o",
        "name,volsize,used,refreservation,volblocksize,origin",
    ];
    if let Some(d) = under {
        argv.extend(["-r", d]);
    }
    let out = c.read(&argv)?;
    let rows: Vec<Vec<&str>> = out
        .lines()
        .map(|l| l.split('\t').collect::<Vec<_>>())
        .filter(|r| r.len() == 6)
        .collect();
    let n = |s: &str| s.parse::<u64>().ok();
    let json = rows
        .iter()
        .map(|r| {
            json!({"name": r[0], "size": n(r[1]), "used": n(r[2]),
                   "sparse": n(r[3]) == Some(0), "block_size": n(r[4]),
                   "origin": (r[5] != "-").then_some(r[5]),
                   "device": format!("/dev/zvol/{}", r[0])})
        })
        .collect();
    let sz = |s: &str| n(s).map(crate::render::size).unwrap_or_else(|| s.into());
    let mut t = vec![
        ["NAME", "SIZE", "USED", "THIN", "BLOCK", "DEVICE"]
            .map(String::from)
            .to_vec(),
    ];
    for r in &rows {
        t.push(vec![
            r[0].into(),
            sz(r[1]),
            sz(r[2]),
            if n(r[3]) == Some(0) { "yes" } else { "no" }.into(),
            sz(r[4]),
            format!("/dev/zvol/{}", r[0]),
        ]);
    }
    Ok((json, crate::render::table(&t)))
}

fn zfs_type(c: &Ctx, name: &str) -> Option<String> {
    get_props(c, name, &["type".into()])
        .ok()?
        .first()
        .map(|(_, v, _)| v.clone())
}

fn run_volume(c: &Ctx, v: &VolumeCmd) -> Result<u8, String> {
    match v {
        VolumeCmd::Create(a) => {
            let mut f = Fill::new(c);
            let volume = match &a.volume {
                Some(d) => d.clone(),
                None => {
                    let parent = f.pick_raw(
                        "dataset",
                        "create under (parent)",
                        &dataset_items(c, "filesystem")?,
                    )?;
                    let name = f.text_raw("name", &format!("Name under {parent}/"), None)?;
                    let d = format!("{parent}/{name}");
                    f.add_word(&d);
                    d
                }
            };
            let size = f.text(&a.size, "size", "Size (e.g. 40G)", None, Some("--size"))?;
            f.done();
            let mut props = a.props.clone();
            if let Some(b) = &a.block_size {
                props.push(format!("volblocksize={b}"));
            }
            let d = DatasetCreate {
                dataset: Some(volume),
                props,
                mountpoint: None,
                volume: Some(size),
                sparse: a.sparse,
            };
            c.execute(&plan_dataset_create(c, &c.machine(), &d)?)
        }
        VolumeCmd::Ls { under } => {
            let (j, t) = volumes(c, under.as_deref())?;
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "volumes": j}));
            } else if j.is_empty() {
                println!("    no zfs volumes (bp zfs volume create)");
            } else {
                print!("{}", crate::render::indent(&t));
            }
            Ok(0)
        }
        VolumeCmd::Resize {
            volume,
            size,
            shrink,
        } => {
            let mut f = Fill::new(c);
            let volume = pick_volume(&mut f, c, volume)?;
            let size = f.text(size, "size", "New size (e.g. 60G)", None, None)?;
            f.done();
            c.execute(&plan_volume_resize(c, &volume, &size, *shrink)?)
        }
        VolumeCmd::Destroy { volume, recursive } => {
            let mut f = Fill::new(c);
            let volume = pick_volume(&mut f, c, volume)?;
            f.done();
            if zfs_type(c, &volume).is_some_and(|t| t != "volume") {
                return Err(format!(
                    "{volume} is a dataset; use bp zfs dataset destroy {volume}"
                ));
            }
            c.execute(&plan_dataset_destroy(c, &volume, *recursive)?)
        }
        VolumeCmd::Clone {
            snapshot,
            volume,
            props,
        } => {
            let mut f = Fill::new(c);
            let snapshot = match snapshot {
                Some(s) => s.clone(),
                None => {
                    let vol = f.pick_raw(
                        "volume",
                        "clone a snapshot of",
                        &dataset_items(c, "volume")?,
                    )?;
                    let snaps: Vec<Item> = c
                        .read(&[
                            "zfs", "list", "-H", "-o", "name", "-t", "snapshot", "-S", "creation",
                            "-d", "1", &vol,
                        ])?
                        .lines()
                        .filter_map(|l| l.trim().split_once('@').map(|(_, n)| n.to_string()))
                        .map(Item::plain)
                        .collect();
                    let n = f.pick_raw(
                        "snapshot",
                        &format!("snapshots of {vol}, newest first"),
                        &snaps,
                    )?;
                    let s = format!("{vol}@{n}");
                    f.add_word(&s);
                    s
                }
            };
            let def = default_clone(&snapshot);
            let volume = f.text(volume, "new volume", "Name of the clone", Some(&def), None)?;
            f.done();
            let a = DatasetClone {
                snapshot: Some(snapshot),
                dataset: Some(volume),
                props: props.clone(),
                mount: None,
                share: false,
            };
            c.execute(&plan_clone(c, &a)?)
        }
    }
}

fn pick_volume(f: &mut Fill, c: &Ctx, given: &Option<String>) -> Result<String, String> {
    match given {
        Some(g) => Ok(g.clone()),
        None => f.pick(
            given,
            "volume",
            "zfs volumes",
            dataset_items(c, "volume")?,
            None,
        ),
    }
}

/// Bytes from a ZFS size like `40G`, `1.5T`, `512M` (powers of 1024, as zfs reads them).
pub fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim().to_ascii_uppercase();
    let t = t.trim_end_matches('B');
    let (num, mul) = match t.chars().last()? {
        'K' => (&t[..t.len() - 1], 1u64 << 10),
        'M' => (&t[..t.len() - 1], 1 << 20),
        'G' => (&t[..t.len() - 1], 1 << 30),
        'T' => (&t[..t.len() - 1], 1 << 40),
        'P' => (&t[..t.len() - 1], 1 << 50),
        _ => (t, 1),
    };
    let n: f64 = num.parse().ok()?;
    (n > 0.0).then_some((n * mul as f64) as u64)
}

fn plan_volume_resize(c: &Ctx, volume: &str, size: &str, shrink: bool) -> Result<Plan, String> {
    let props = get_props(
        c,
        volume,
        &["type".into(), "volsize".into(), "volblocksize".into()],
    )
    .map_err(|_| format!("no zfs volume {volume}; see bp zfs volume ls"))?;
    let get = |k: &str| {
        props
            .iter()
            .find(|(p, _, _)| p == k)
            .map(|(_, v, _)| v.clone())
    };
    if get("type").as_deref() != Some("volume") {
        return Err(format!("{volume} is not a volume (bp zfs volume ls)"));
    }
    let old: u64 = get("volsize").and_then(|v| v.parse().ok()).unwrap_or(0);
    let new = parse_size(size).ok_or_else(|| format!("can't read size {size} (e.g. 60G)"))?;
    let bs: u64 = get("volblocksize")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    if bs > 1 && new % bs != 0 {
        return Err(format!(
            "{size} isn't a multiple of the volume's block size ({})",
            crate::render::size(bs)
        ));
    }
    let action = format!(
        "resize zfs volume {volume} from {} to {}",
        crate::render::size(old),
        crate::render::size(new)
    );
    if new == old {
        return Ok(Plan::unchanged(action));
    }
    let mut p = Plan::new(action);
    if new < old {
        if !shrink {
            return Err(format!(
                "{size} is smaller than {volume} ({}); shrinking cuts off the end of the disk. Shrink what's inside first, then add --shrink",
                crate::render::size(old)
            ));
        }
        p.destroys.push(format!(
            "the last {} of {volume}",
            crate::render::size(old - new)
        ));
        p.confirm_word = Some(volume.to_string());
    } else {
        p.notes.push(
            "the guest (or iSCSI initiator) sees the new size after a rescan; grow its partition and filesystem there".into(),
        );
    }
    p.run(&["zfs", "set", &format!("volsize={new}"), volume]);
    Ok(p)
}

fn plan_dataset_create(c: &Ctx, m: &Machine, a: &DatasetCreate) -> Result<Plan, String> {
    let dataset = a.dataset.as_deref().ok_or("no dataset given")?;
    let pool = dataset.split('/').next().unwrap_or_default();
    if !dataset.contains('/') {
        return Err(format!(
            "{} is a pool name; datasets look like {pool}/name",
            dataset
        ));
    }
    if find_pool(m, pool).is_none() {
        return Err(no_pool(pool));
    }
    let mut props = parse_props(&a.props)?;
    if let Some(mp) = &a.mountpoint {
        super::check_mountpoint(mp)?;
        props.push(("mountpoint".into(), mp.clone()));
    }
    let what = if a.volume.is_some() {
        "zvol"
    } else {
        "dataset"
    };
    let action = format!("create zfs {what} {}", dataset);
    if dataset_exists(c, dataset) {
        let names: Vec<String> = props.iter().map(|(k, _)| k.clone()).collect();
        let have = if names.is_empty() {
            vec![]
        } else {
            get_props(c, dataset, &names)?
        };
        let differs: Vec<String> = props
            .iter()
            .filter(|(k, v)| !have.iter().any(|(hk, hv, _)| hk == k && hv == v))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if differs.is_empty() {
            return Ok(Plan::unchanged(action));
        }
        return Err(format!(
            "{} already exists with other values; use `bp zfs dataset set {} {}`",
            dataset,
            dataset,
            differs.join(" ")
        ));
    }
    let mut p = Plan::new(action);
    let mut argv: Vec<String> = vec!["zfs".into(), "create".into()];
    if let Some(size) = &a.volume {
        if a.sparse {
            argv.push("-s".into());
        }
        argv.extend(["-V".into(), size.clone()]);
    }
    for (k, v) in props {
        argv.extend(["-o".into(), format!("{k}={v}")]);
    }
    argv.push(dataset.to_string());
    p.run(&argv);
    Ok(p)
}

fn plan_dataset_destroy(c: &Ctx, dataset: &str, recursive: bool) -> Result<Plan, String> {
    if !dataset.contains('/') {
        return Err(format!(
            "{dataset} is a pool; use `bp zfs pool destroy {dataset}`"
        ));
    }
    if !dataset_exists(c, dataset) {
        return Ok(Plan::unchanged(format!(
            "destroy zfs dataset {dataset} (no such dataset)"
        )));
    }
    let mut p = Plan::new(format!("destroy zfs dataset {dataset}"));
    let used = get_props(c, dataset, &["used".into()])
        .ok()
        .and_then(|v| v.first().and_then(|(_, u, _)| u.parse::<u64>().ok()));
    p.destroys.push(format!(
        "{dataset}{}",
        used.map(|u| format!(" ({} used)", crate::render::size(u)))
            .unwrap_or_default()
    ));
    // Children and snapshots: `zfs destroy` refuses them without -r.
    let items: Vec<super::Content> = c
        .read(&[
            "zfs",
            "list",
            "-Hp",
            "-o",
            "name,used,type",
            "-r",
            "-t",
            "all",
            dataset,
        ])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            (f.len() == 3 && f[0] != dataset).then(|| super::Content {
                name: f[0].to_string(),
                kind: match f[2] {
                    "volume" => "zvol".into(),
                    "filesystem" => "dataset".into(),
                    t => t.to_string(),
                },
                used: f[1].parse().ok(),
            })
        })
        .collect();
    let recursive = super::guard_contents(c, &mut p, dataset, &items, recursive)?;
    p.confirm_word = Some(dataset.into());
    if recursive {
        p.run(&["zfs", "destroy", "-r", dataset]);
    } else {
        p.run(&["zfs", "destroy", dataset]);
    }
    Ok(p)
}

pub(crate) fn plan_clone(c: &Ctx, a: &DatasetClone) -> Result<Plan, String> {
    let snapshot = a.snapshot.as_deref().ok_or("no snapshot given")?;
    let dataset = a.dataset.as_deref().ok_or("no dataset given")?;
    let Some((src, _)) = snapshot.split_once('@') else {
        return Err(format!(
            "{} is not a snapshot; give DATASET@NAME (see `bp snapshot ls`)",
            snapshot
        ));
    };
    let pool = |d: &str| d.split('/').next().unwrap_or(d).to_string();
    if pool(src) != pool(dataset) {
        return Err(format!(
            "a clone must be in the same pool as its snapshot ({})",
            pool(src)
        ));
    }
    if !dataset.contains('/') {
        return Err(format!("{} is a pool name; give POOL/NAME", dataset));
    }
    let action = format!("clone {} as {}", snapshot, dataset);
    if dataset_exists(c, dataset) {
        let origin = get_props(c, dataset, &["origin".into()])?
            .first()
            .map(|(_, v, _)| v.clone())
            .unwrap_or_default();
        if origin == snapshot {
            return Ok(Plan::unchanged(action));
        }
        return Err(format!("{} already exists", dataset));
    }
    if !dataset_exists(c, snapshot) {
        return Err(format!(
            "no snapshot {}; see `bp snapshot ls zfs {src}`",
            snapshot
        ));
    }
    // A volume has no mount or share properties: zfs refuses them on a zvol.
    let vol = zfs_type(c, src).as_deref() == Some("volume");
    if vol && a.mount.is_some() {
        return Err(format!(
            "{src} is a volume: its clone is a block device, /dev/zvol/{dataset}, not a mount"
        ));
    }
    let mut props = clone_props(a, vol)?;
    let mut p = Plan::new(action);
    if let Some(path) = a.mount.as_deref() {
        if !path.is_empty() {
            props.push(("mountpoint".into(), path.into()));
        }
        let mnt = if path.is_empty() {
            inherited_mountpoint(c, dataset)
        } else {
            Some(path.to_string())
        };
        if let Some(share) = mnt.as_deref().and_then(|m| samba_share_over(c, m)) {
            p.warn(format!(
                "the clone mounts inside Samba share path {share}, so it is visible there"
            ));
        }
    }
    let mut argv: Vec<String> = vec!["zfs".into(), "clone".into()];
    for (k, v) in &props {
        argv.extend(["-o".into(), format!("{k}={v}")]);
    }
    argv.extend([snapshot.to_string(), dataset.to_string()]);
    p.run(&argv);
    if vol {
        p.notes.push(format!("the clone is /dev/zvol/{dataset}"));
    } else if a.mount.is_none()
        && !props
            .iter()
            .any(|(k, _)| k == "canmount" || k == "mountpoint")
    {
        p.warn(format!(
            "not mounted (canmount=noauto): mount it with `zfs mount {}`, or clone with --mount",
            dataset
        ));
    }
    p.warn(format!(
        "{} depends on {} until promoted: the snapshot can't be destroyed while the clone exists",
        dataset, snapshot
    ));
    Ok(p)
}

/// Clone properties: the user's `-o`, plus bp's safe defaults for what they left out
/// (not mounted, not shared), so a clone of old data isn't exposed by inheritance.
fn clone_props(a: &DatasetClone, volume: bool) -> Result<Vec<(String, String)>, String> {
    let mut props = parse_props(&a.props)?;
    if volume {
        return Ok(props);
    }
    let mut default = |k: &str, v: &str| {
        if !props.iter().any(|(pk, _)| pk == k) {
            props.push((k.into(), v.into()));
        }
    };
    if a.mount.is_none() {
        default("canmount", "noauto");
    }
    if !a.share {
        default("sharenfs", "off");
        default("sharesmb", "off");
    }
    Ok(props)
}

/// Where a new dataset would mount by inheritance: its parent's mountpoint plus its name.
fn inherited_mountpoint(c: &Ctx, dataset: &str) -> Option<String> {
    let (parent, name) = dataset.rsplit_once('/')?;
    let mp = get_props(c, parent, &["mountpoint".into()]).ok()?;
    let base = &mp.first()?.1;
    base.starts_with('/')
        .then(|| format!("{}/{name}", base.trim_end_matches('/')))
}

/// The `path =` of a Samba share that contains `mount`, if any.
fn samba_share_over(c: &Ctx, mount: &str) -> Option<String> {
    let conf = c.host.read("/etc/samba/smb.conf")?;
    conf.lines()
        .filter_map(|l| {
            let (k, v) = l.trim().split_once('=')?;
            (k.trim().eq_ignore_ascii_case("path"))
                .then(|| v.trim().trim_end_matches('/').to_string())
        })
        .find(|p| !p.is_empty() && (mount == p || mount.starts_with(&format!("{p}/"))))
}

fn plan_mount(c: &Ctx, ds: &str, mount: bool) -> Result<Plan, String> {
    if !dataset_exists(c, ds) {
        return Err(format!("no zfs dataset {ds}"));
    }
    let props = get_props(c, ds, &["mounted".into(), "mountpoint".into()])?;
    let get = |k: &str| {
        props
            .iter()
            .find(|(n, _, _)| n == k)
            .map(|(_, v, _)| v.clone())
            .unwrap_or_default()
    };
    let (mounted, mp) = (get("mounted") == "yes", get("mountpoint"));
    if mount {
        if mounted {
            return Ok(Plan::unchanged(format!("mount {ds} (already at {mp})")));
        }
        if mp == "none" || mp == "legacy" || mp == "-" {
            return Err(format!(
                "{ds} has mountpoint={mp}; set one first: bp zfs dataset set {ds} mountpoint=/PATH"
            ));
        }
        let mut p = Plan::new(format!("mount {ds} at {mp}"));
        p.run(&["zfs", "mount", ds]);
        Ok(p)
    } else {
        if !mounted {
            return Ok(Plan::unchanged(format!("unmount {ds} (not mounted)")));
        }
        let mut p = Plan::new(format!("unmount {ds} from {mp}"));
        p.run(&["zfs", "unmount", ds]);
        Ok(p)
    }
}

fn plan_promote(c: &Ctx, clone: &str) -> Result<Plan, String> {
    if !dataset_exists(c, clone) {
        return Err(format!("no zfs dataset {clone}"));
    }
    let origin = get_props(c, clone, &["origin".into()])?
        .first()
        .map(|(_, v, _)| v.clone())
        .unwrap_or_default();
    let action = format!("promote {clone}");
    let Some((parent, _)) = origin.split_once('@') else {
        return Ok(Plan::unchanged(format!("{action} (not a clone)")));
    };
    // Snapshots of the parent up to and including the origin move to the clone.
    let snaps = c.read(&[
        "zfs",
        "list",
        "-H",
        "-o",
        "name",
        "-s",
        "createtxg",
        "-t",
        "snapshot",
        "-d",
        "1",
        parent,
    ])?;
    let mut moving = 0;
    for l in snaps.lines() {
        moving += 1;
        if l.trim() == origin {
            break;
        }
    }
    let mut p = Plan::new(action);
    p.run(&["zfs", "promote", clone]);
    p.warn(format!(
        "{moving} snapshot(s) of {parent} up to {origin} move to {clone}; \
         {parent} then depends on {clone} (destroy it with `bp zfs dataset destroy {parent}` if not needed)"
    ));
    Ok(p)
}

fn plan_set(c: &Ctx, dataset: &str, props: &[(String, String)]) -> Result<Plan, String> {
    let names: Vec<String> = props.iter().map(|(k, _)| k.clone()).collect();
    let have = get_props(c, dataset, &names)?;
    let todo: Vec<String> = props
        .iter()
        .filter(|(k, v)| !have.iter().any(|(hk, hv, _)| hk == k && hv == v))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let action = format!("set {} on {dataset}", names.join(", "));
    if todo.is_empty() {
        return Ok(Plan::unchanged(action));
    }
    let mut p = Plan::new(action);
    let mut argv = vec!["zfs".to_string(), "set".into()];
    argv.extend(todo);
    argv.push(dataset.into());
    p.run(&argv);
    Ok(p)
}

/// Pool names from `zpool import` output.
pub(crate) fn importable(text: &str) -> Vec<serde_json::Value> {
    let mut out = vec![];
    let mut cur: Option<(String, String)> = None;
    for l in text.lines() {
        let t = l.trim();
        if let Some(n) = t.strip_prefix("pool: ") {
            if let Some((n, s)) = cur.take() {
                out.push(json!({"name": n, "state": s}));
            }
            cur = Some((n.to_string(), String::new()));
        } else if let (Some(s), Some(c)) = (t.strip_prefix("state: "), cur.as_mut()) {
            c.1 = s.to_lowercase();
        }
    }
    if let Some((n, s)) = cur {
        out.push(json!({"name": n, "state": s}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FixtureHost;
    use crate::plan::Exec;

    #[test]
    fn clone_defaults() {
        let a = |props: &[&str], mount: Option<&str>, share: bool| DatasetClone {
            snapshot: Some("tank/m@s".into()),
            dataset: Some("tank/c".into()),
            props: props.iter().map(|s| s.to_string()).collect(),
            mount: mount.map(String::from),
            share,
        };
        let keys = |d: &DatasetClone| {
            clone_props(d, false)
                .unwrap()
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys(&a(&[], None, false)),
            ["canmount=noauto", "sharenfs=off", "sharesmb=off"]
        );
        assert_eq!(keys(&a(&[], Some(""), true)), Vec::<String>::new());
        assert_eq!(
            keys(&a(&["sharenfs=on"], Some("/x"), false)),
            ["sharenfs=on", "sharesmb=off"]
        );
        // A volume gets none of them (zfs refuses them on a zvol).
        assert!(clone_props(&a(&[], None, false), true).unwrap().is_empty());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("40G"), Some(40 << 30));
        assert_eq!(parse_size("1.5t"), Some(3 << 39));
        assert_eq!(parse_size("512MiB".trim_end_matches("iB")), Some(512 << 20));
        assert_eq!(parse_size("x"), None);
    }

    fn ctx(h: &FixtureHost) -> Ctx<'_> {
        Ctx {
            host: h,
            exec: Exec {
                dry_run: true,
                yes: false,
                json: false,
                no_input: true,
            },
        }
    }

    fn fixture() -> FixtureHost {
        FixtureHost::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mixed"))
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn layouts() {
        let g = parse_layout(&s(&[
            "mirror", "a", "b", "mirror", "c", "d", "log", "mirror", "e", "f", "cache", "g",
            "spare", "h",
        ]))
        .unwrap();
        assert_eq!(g.len(), 5);
        assert_eq!(g[2].word, "log mirror");
        assert_eq!(g[3].word, "cache");
        assert_eq!(describe(&g), "2 x mirror, 4 disks");
        assert_eq!(
            describe(&parse_layout(&s(&["a"])).unwrap()),
            "stripe, 1 disk"
        );
        assert!(
            parse_layout(&s(&["raidz2", "a", "b"]))
                .unwrap_err()
                .contains("at least 3")
        );
        assert!(parse_layout(&s(&["mirror", "a"])).is_err());
        let g = parse_layout(&s(&["raidz", "a", "b", "c", "special", "mirror", "d", "e"])).unwrap();
        assert_eq!(g[1].word, "special mirror");
    }

    #[test]
    fn create_plan() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        let a = PoolCreate {
            pool: Some("fast".into()),
            layout: s(&["mirror", "sdf", "sdg"]),
            pool_props: vec![],
            fs_props: s(&["compression=zstd"]),
            mountpoint: Some("/srv/fast".into()),
            force: true,
        };
        let p = plan_create(&c, &m, &a).unwrap();
        let text = p.render();
        assert!(
            text.starts_with("create zfs pool fast (mirror, 2 disks)\n"),
            "{text}"
        );
        assert!(text.contains(
            "$ wipefs -a /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010-part1"
        ));
        assert!(text.contains(
            "$ zpool create -o ashift=12 -O xattr=sa -O acltype=posixacl -O relatime=on -O compression=zstd -m /srv/fast fast mirror /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000009 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010"
        ), "{text}");
        assert_eq!(p.confirm_word.as_deref(), Some("fast"));
        // Without --force the stale label refuses.
        let a = PoolCreate { force: false, ..a };
        assert!(
            plan_create(&c, &m, &a)
                .unwrap_err()
                .contains("old signatures")
        );
    }

    #[test]
    fn create_existing_is_idempotent() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        let a = PoolCreate {
            pool: Some("tank".into()),
            layout: s(&["raidz", "sda", "sdb", "sdc"]),
            pool_props: vec![],
            fs_props: vec![],
            mountpoint: None,
            force: false,
        };
        assert!(!plan_create(&c, &m, &a).unwrap().changed);
        let a = PoolCreate {
            layout: s(&["mirror", "sdf", "sdg"]),
            ..a
        };
        assert!(
            plan_create(&c, &m, &a)
                .unwrap_err()
                .contains("already exists")
        );
    }

    #[test]
    fn destroy_plan() {
        let h = fixture();
        let c = ctx(&h);
        let m = Machine::read(&h);
        // Without a terminal, datasets on it need --recursive.
        let e = plan_destroy(&c, &m, "tank", false, false).unwrap_err();
        assert!(e.contains("add --recursive"), "{e}");
        assert!(e.contains("bp zfs dataset destroy"), "{e}");
        let p = plan_destroy(&c, &m, "tank", true, false).unwrap();
        assert_eq!(p.confirm_word.as_deref(), Some("tank"));
        assert!(p.destroys[0].starts_with("pool tank"), "{:?}", p.destroys);
        assert!(p.destroys[1].contains(" dataset"), "{:?}", p.destroys);
        assert!(p.destroys[2].starts_with("  tank/"), "{:?}", p.destroys);
        let text = p.render();
        assert!(text.contains("$ zpool labelclear -f /dev/sda1\n"), "{text}");
        assert!(
            text.contains("$ wipefs -a /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000003\n"),
            "{text}"
        );
        assert_eq!(
            plan_destroy(&c, &m, "tank", true, true)
                .unwrap()
                .steps
                .len(),
            1
        );
        assert!(!plan_destroy(&c, &m, "nope", false, false).unwrap().changed);
    }

    #[test]
    fn import_list() {
        let t = "   pool: old\n     id: 1\n  state: ONLINE\n action: ...\n\n   pool: b\n  state: DEGRADED\n";
        assert_eq!(
            importable(t),
            vec![
                json!({"name":"old","state":"online"}),
                json!({"name":"b","state":"degraded"})
            ]
        );
    }

    fn leaf(disk: &str, state: &str) -> DiskNode {
        DiskNode::Member(crate::model::Member {
            name: format!("/dev/disk/by-id/ata-{disk}-part1"),
            disk: Some(disk.into()),
            device: Some(format!("{disk}1")),
            size: Some(1000),
            model: None,
            serial: None,
            by_id: None,
            state: state.into(),
            health: crate::model::Health::Ok,
        })
    }

    fn group(name: &str, children: Vec<DiskNode>) -> DiskNode {
        DiskNode::Group {
            name: name.into(),
            state: None,
            children,
        }
    }

    #[test]
    fn attach_targets() {
        let disks = vec![
            group(
                "raidz2-0",
                vec![leaf("sda", "online"), leaf("sdb", "online")],
            ),
            group(
                "mirror-1",
                vec![leaf("sdc", "faulted"), leaf("sdd", "online")],
            ),
            leaf("sde", "online"),
            group(
                "logs",
                vec![group("mirror-3", vec![leaf("nvme0n1", "online")])],
            ),
            group("spares", vec![leaf("sdf", "avail")]),
            group("cache", vec![leaf("sdg", "online")]),
        ];
        let v = attachable(&disks);
        assert_eq!(v.len(), 4);
        let r = find_vdev(&v, "sdb").unwrap();
        assert_eq!(
            (r.kind, r.target()),
            (VdevKind::Raidz, "raidz2-0".to_string())
        );
        // A mirror is attached to through an online leaf.
        let m = find_vdev(&v, "mirror-1").unwrap();
        assert_eq!(m.target(), "/dev/disk/by-id/ata-sdd-part1");
        let s = find_vdev(&v, "/dev/sde").unwrap();
        assert_eq!((s.kind, s.label()), (VdevKind::Single, "sde".to_string()));
        assert_eq!(find_vdev(&v, "nvme0n1").unwrap().class, "logs");
        assert!(find_vdev(&v, "sdf").is_none());
    }

    #[test]
    fn expand_room() {
        let disks = vec![group(
            "mirror-0",
            vec![leaf("loop25", "online"), leaf("loop26", "online")],
        )];
        let v = attachable(&disks);
        let listed = "bptest_gz\t251658240\n\tmirror-0\t251658240\n\
                      \t\t/dev/disk/by-id/ata-loop25-part1\t536870912\n\
                      \t\t/dev/disk/by-id/ata-loop26-part1\t536870912\n";
        let sizes = parse_vdev_sizes(listed);
        assert_eq!(room_per_disk(&sizes, &v), 536870912 - 251658240);
        let same =
            "mirror-0\t536870912\nata-loop25-part1\t540000000\nata-loop26-part1\t540000000\n";
        assert_eq!(room_per_disk(&parse_vdev_sizes(same), &v), 0);
    }
}
