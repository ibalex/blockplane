//! `bp btrfs`: Btrfs filesystems (on disks or on md arrays) and subvolumes.

use clap::{Args, Subcommand};
use serde_json::json;

use super::{Ctx, check_mountpoint, print_json};
use crate::ask::{self, Fill, Item};
use crate::model::{Array, Backend, DiskNode, Health, JSON_VERSION, Member};
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

#[derive(Subcommand)]
pub enum BtrfsCmd {
    /// Btrfs filesystems, then their subvolumes
    Ls,
    /// Make a Btrfs filesystem on one or more devices (disks or md arrays)
    Create(Create),
    /// Add, remove or replace devices
    #[command(subcommand)]
    Device(DeviceCmd),
    /// Rebalance; with --data/--metadata, convert to another profile
    Balance(Balance),
    /// Use the full size of every device (after replacing them with bigger ones)
    Resize { array: Option<String> },
    /// Subvolumes: create, delete, ls
    #[command(subcommand)]
    Subvolume(SubvolCmd),
    /// Mount the filesystem (or one subvolume) and add it to /etc/fstab
    Mount(Mount),
    /// Unmount the filesystem everywhere, forget it in /etc/fstab and erase its
    /// signature from its devices, so they come back free
    Destroy {
        /// Label (left out: picked from a list)
        array: Option<String>,
        /// Also destroy its subvolumes (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
        /// Leave the Btrfs signature on the devices (only unmount and forget it)
        #[arg(long)]
        keep_labels: bool,
    },
}

#[derive(Args)]
pub struct Create {
    /// Disks or md arrays (left out: picked from a list)
    pub devices: Vec<String>,
    /// Filesystem label; bp uses it as the array name (left out: asked)
    #[arg(short = 'L', long)]
    pub label: Option<String>,
    /// Data profile (default: single on one device, raid1 on more)
    #[arg(short, long)]
    pub data: Option<String>,
    /// Metadata profile (default: dup on one device, raid1 on more)
    #[arg(short, long)]
    pub metadata: Option<String>,
    /// Mount it here and add it to /etc/fstab
    #[arg(long, value_name = "PATH")]
    pub mount: Option<String>,
    /// Wipe old signatures on the devices (never touches devices in use)
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand)]
pub enum DeviceCmd {
    /// Add a device to the filesystem
    Add {
        array: Option<String>,
        device: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Remove a device (its data moves to the others first)
    Remove {
        array: Option<String>,
        device: Option<String>,
    },
    /// Copy a device onto a new one (btrfs replace); the old one may already be gone
    #[command(
        after_help = "  bp btrfs device replace data sdc sdh       sdc failing or being retired
  bp btrfs device replace data missing sdh   a device that is gone (mounted -o degraded)
A bigger new device: once the copy finishes, bp btrfs resize data"
    )]
    Replace {
        array: Option<String>,
        /// The device to replace, or `missing` (left out: picked)
        old: Option<String>,
        /// The new device (left out: picked from the free disks)
        new: Option<String>,
        /// Wipe old signatures on the new device
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args)]
pub struct Balance {
    pub array: Option<String>,
    /// Convert data to this profile (single, dup, raid0, raid1, raid1c3, raid10, ...)
    #[arg(short, long)]
    pub data: Option<String>,
    /// Convert metadata to this profile
    #[arg(short, long)]
    pub metadata: Option<String>,
}

#[derive(Subcommand)]
pub enum SubvolCmd {
    /// Create a subvolume at the top of the filesystem, optionally mounted
    Create {
        array: Option<String>,
        name: Option<String>,
        /// Mount it here and add it to /etc/fstab
        #[arg(long, value_name = "PATH")]
        mount: Option<String>,
    },
    /// Delete a subvolume and its data
    Delete {
        array: Option<String>,
        name: Option<String>,
    },
    /// List subvolumes
    Ls { array: Option<String> },
}

#[derive(Args)]
pub struct Mount {
    pub array: Option<String>,
    pub path: Option<String>,
    /// Mount this subvolume instead of the top level
    #[arg(long)]
    pub subvol: Option<String>,
    /// Mount now only; don't add it to /etc/fstab
    #[arg(long)]
    pub no_fstab: bool,
}

const PROFILES: &[&str] = &[
    "single", "dup", "raid0", "raid1", "raid1c3", "raid1c4", "raid10", "raid5", "raid6",
];

fn check_profile(p: &str) -> Result<(), String> {
    if PROFILES.contains(&p) {
        Ok(())
    } else {
        Err(format!(
            "unknown btrfs profile {p}; one of {}",
            PROFILES.join(", ")
        ))
    }
}

pub fn run(c: &Ctx, cmd: &BtrfsCmd) -> Result<u8, String> {
    c.require("btrfs")?;
    let m = c.machine();
    match cmd {
        BtrfsCmd::Ls => super::backend_ls(c, Backend::Btrfs, "FILESYSTEMS", "SUBVOLUMES"),
        BtrfsCmd::Create(a) => {
            let a = &fill_create(c, &m, a)?;
            let label = a.label.clone().unwrap_or_default();
            c.execute_and_show(&plan_create(c, &m, a)?, Backend::Btrfs, &label)
        }
        BtrfsCmd::Device(DeviceCmd::Add {
            array,
            device,
            force,
        }) => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, array)?)?;
            let device = &f.pick(
                device,
                "device",
                "devices to add",
                ask::new_devices(&m),
                None,
            )?;
            f.done();
            let mp = any_mount(&m, a)?;
            let checked = safety::check_new(&m, c.host, std::slice::from_ref(device), *force)?;
            let d = &checked.devices[0];
            let mut p = Plan::new(format!("add {} to btrfs {}", d.kname, a.name));
            p.warnings = checked.warnings.clone();
            for w in &checked.wipe {
                p.run(&["wipefs", "-a", w]);
            }
            p.run(&["btrfs", "device", "add", &d.path, &mp]);
            p.warn(format!(
                "existing data stays where it is until a balance: bp btrfs balance {}",
                a.name
            ));
            p.destroys.push(format!("everything on {}", d.kname));
            p.confirm_word = Some(d.kname.clone());
            c.execute_and_show(&p, Backend::Btrfs, &a.name)
        }
        BtrfsCmd::Device(DeviceCmd::Remove { array, device }) => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, array)?)?;
            let items = member_devs(a).into_iter().map(Item::plain).collect();
            let device = &f.pick(
                device,
                "device",
                &format!("devices of {}", a.name),
                items,
                None,
            )?;
            f.done();
            let mp = any_mount(&m, a)?;
            let d = safety::resolve(&m, c.host, device)?;
            if !member_devs(a).contains(&d.kname) {
                return Err(format!("{} is not a device of btrfs {}", d.kname, a.name));
            }
            let mut p = Plan::new(format!("remove {} from btrfs {}", d.kname, a.name));
            p.run(&[
                "btrfs",
                "device",
                "remove",
                &format!("/dev/{}", d.kname),
                &mp,
            ]);
            p.warn("its data is moved to the other devices first; this can take hours");
            c.execute_and_show(&p, Backend::Btrfs, &a.name)
        }
        BtrfsCmd::Device(DeviceCmd::Replace {
            array,
            old,
            new,
            force,
        }) => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, array)?)?;
            let mp = any_mount(&m, a)?;
            let ids = devids(c, &mp);
            let items = ids
                .iter()
                .map(|(id, _, path)| {
                    if path.starts_with('/') {
                        Item::plain(path.rsplit('/').next().unwrap_or(path))
                    } else {
                        Item {
                            value: "missing".into(),
                            label: format!("missing (devid {id})"),
                        }
                    }
                })
                .collect();
            let old = &f.pick(
                old,
                "device",
                &format!("devices of {}", a.name),
                items,
                None,
            )?;
            let new = &f.pick(new, "device", "new device", ask::new_devices(&m), None)?;
            f.done();
            let p = plan_replace(c, &m, a, &mp, &ids, old, new, *force)?;
            c.execute_and_show(&p, Backend::Btrfs, &a.name)
        }
        BtrfsCmd::Resize { array } => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, array)?)?;
            f.done();
            let mp = any_mount(&m, a)?;
            let mut p = Plan::new(format!(
                "grow btrfs {} to the full size of its devices",
                a.name
            ));
            for (id, size, path) in devids(c, &mp) {
                let k = path.rsplit('/').next().unwrap_or(&path);
                let real = m
                    .block
                    .devs
                    .values()
                    .find(|d| d.kname == k || d.name == k)
                    .map(|d| d.size)
                    .unwrap_or(0);
                if real > size {
                    p.run(&["btrfs", "filesystem", "resize", &format!("{id}:max"), &mp]);
                }
            }
            if p.steps.is_empty() {
                p = Plan::unchanged(format!(
                    "grow btrfs {} (every device is already used in full)",
                    a.name
                ));
            }
            c.execute_and_show(&p, Backend::Btrfs, &a.name)
        }
        BtrfsCmd::Balance(b) => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, &b.array)?)?;
            f.done();
            let mp = any_mount(&m, a)?;
            let mut argv = vec!["btrfs".to_string(), "balance".into(), "start".into()];
            let action = if b.data.is_none() && b.metadata.is_none() {
                // A light balance: only chunks under half full, which frees space
                // without rewriting everything.
                argv.extend(["-dusage=50".into(), "-musage=50".into()]);
                format!("balance btrfs {} (chunks under 50% full)", a.name)
            } else {
                let mut parts = vec![];
                if let Some(d) = &b.data {
                    check_profile(d)?;
                    argv.push(format!("-dconvert={d}"));
                    parts.push(format!("data to {d}"));
                }
                if let Some(md) = &b.metadata {
                    check_profile(md)?;
                    argv.push(format!("-mconvert={md}"));
                    parts.push(format!("metadata to {md}"));
                }
                format!("convert btrfs {}: {}", a.name, parts.join(", "))
            };
            argv.push(mp);
            let mut p = Plan::new(action);
            p.run(&argv);
            c.execute(&p)
        }
        BtrfsCmd::Subvolume(SubvolCmd::Create { array, name, mount }) => {
            let mut f = Fill::new(c);
            let array = pick_fs(&mut f, c, &m, array)?;
            let name = f.text(
                name,
                "subvolume name",
                "Name of the new subvolume",
                None,
                None,
            )?;
            f.done();
            c.execute(&plan_subvol_create(c, &m, &array, &name, mount.as_deref())?)
        }
        BtrfsCmd::Subvolume(SubvolCmd::Delete { array, name }) => {
            let mut f = Fill::new(c);
            let array = pick_fs(&mut f, c, &m, array)?;
            let name = match name {
                Some(n) => n.clone(),
                None => {
                    let a = find(c, &m, &array)?;
                    let mp = any_mount(&m, &a)?;
                    let items: Vec<Item> = subvolumes(c, &mp)?
                        .into_iter()
                        .map(|(_, p)| Item::plain(p))
                        .collect();
                    f.pick(
                        name,
                        "subvolume",
                        &format!("subvolumes of {array}"),
                        items,
                        None,
                    )?
                }
            };
            f.done();
            c.execute(&plan_subvol_delete(c, &m, &array, &name)?)
        }
        BtrfsCmd::Subvolume(SubvolCmd::Ls { array }) => {
            let mut f = Fill::new(c);
            let a = &find(c, &m, &pick_fs(&mut f, c, &m, array)?)?;
            f.done();
            let mp = any_mount(&m, a)?;
            let subs = subvolumes(c, &mp)?;
            if c.json() {
                let v: Vec<_> = subs
                    .iter()
                    .map(|(id, p)| json!({"id": id, "path": p}))
                    .collect();
                print_json(json!({"version": JSON_VERSION, "array": a.name, "subvolumes": v}));
            } else {
                let mut t = vec![vec!["ID".to_string(), "PATH".into()]];
                t.extend(subs.into_iter().map(|(id, p)| vec![id.to_string(), p]));
                print!("{}", crate::render::table(&t));
            }
            Ok(0)
        }
        BtrfsCmd::Destroy {
            array,
            recursive,
            keep_labels,
        } => {
            let mut f = Fill::new(c);
            let array = pick_fs(&mut f, c, &m, array)?;
            f.done();
            c.execute(&plan_destroy(c, &m, &array, *recursive, *keep_labels)?)
        }
        BtrfsCmd::Mount(mt) => {
            let mut f = Fill::new(c);
            let array = pick_fs(&mut f, c, &m, &mt.array)?;
            let path = f.text(&mt.path, "path", "Mount at (an absolute path)", None, None)?;
            f.done();
            c.execute(&plan_mount(
                c,
                &m,
                &array,
                &path,
                mt.subvol.as_deref(),
                !mt.no_fstab,
            )?)
        }
    }
}

/// `btrfs subvolume list`: (id, path) pairs.
fn subvolumes(c: &Ctx, mount: &str) -> Result<Vec<(u64, String)>, String> {
    Ok(c.read(&["btrfs", "subvolume", "list", mount])?
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let id = f.get(1)?.parse().ok()?;
            let i = f.iter().position(|w| *w == "path")?;
            Some((id, f[i + 1..].join(" ")))
        })
        .collect())
}

/// The filesystem as given, or picked: Btrfs arrays and labeled single-device ones.
fn pick_fs(f: &mut Fill, c: &Ctx, m: &Machine, given: &Option<String>) -> Result<String, String> {
    if let Some(g) = given {
        return Ok(g.clone());
    }
    let mut names: Vec<String> = btrfs_arrays(m).map(|a| a.name.clone()).collect();
    // Mounted filesystems by their sysfs label too (lsblk leaves out loop devices).
    let mut labels: Vec<String> = m
        .block
        .devs
        .values()
        .filter(|d| d.fstype.as_deref() == Some("btrfs"))
        .filter_map(|d| d.label.clone())
        .chain(
            c.host
                .list("/sys/fs/btrfs")
                .into_iter()
                .filter_map(|u| c.host.read(&format!("/sys/fs/btrfs/{u}/label")))
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty()),
        )
        .collect();
    labels.sort();
    for l in labels {
        if !names.contains(&l) {
            names.push(l);
        }
    }
    let items = names.into_iter().map(Item::plain).collect();
    f.pick(
        given,
        "filesystem",
        "btrfs filesystems (by label)",
        items,
        None,
    )
}

fn fill_create(c: &Ctx, m: &Machine, a: &Create) -> Result<Create, String> {
    let mut f = Fill::new(c);
    let devices = f.pick_many(
        &a.devices,
        "devices",
        "devices for the new filesystem (more than one: raid1 by default)",
        ask::new_devices(m),
        1,
    )?;
    let label = f.text(
        &a.label,
        "label",
        "Label (the array name)",
        Some("data"),
        Some("-L"),
    )?;
    f.done();
    Ok(Create {
        devices,
        label: Some(label),
        data: a.data.clone(),
        metadata: a.metadata.clone(),
        mount: a.mount.clone(),
        force: a.force,
    })
}

fn btrfs_arrays(m: &Machine) -> impl Iterator<Item = &Array> {
    m.inv.arrays.iter().filter(|a| {
        a.backends.first() == Some(&Backend::Btrfs) || a.layers.iter().any(|l| l == "btrfs")
    })
}

/// A Btrfs filesystem by label (array name), or an md array carrying Btrfs. A
/// single-device Btrfs isn't an array in `bp ls`, but `bp btrfs` works on it too
/// (to add a second device, say), so it is found by its label here.
fn find(c: &Ctx, m: &Machine, name: &str) -> Result<Array, String> {
    if let Some(a) = btrfs_arrays(m).find(|a| a.name == name) {
        return Ok(a.clone());
    }
    let from_lsblk = m
        .block
        .devs
        .values()
        .filter(|d| d.fstype.as_deref() == Some("btrfs") && d.label.as_deref() == Some(name))
        .map(|d| d.kname.clone());
    let from_sysfs = c
        .host
        .list("/sys/fs/btrfs")
        .into_iter()
        .filter(|u| {
            c.host
                .read(&format!("/sys/fs/btrfs/{u}/label"))
                .is_some_and(|l| l.trim() == name)
        })
        .flat_map(|u| c.host.list(&format!("/sys/fs/btrfs/{u}/devices")));
    let mut devs: Vec<String> = from_lsblk.chain(from_sysfs).collect();
    devs.sort();
    devs.dedup();
    if devs.is_empty() {
        return Err(format!("no btrfs filesystem {name}; see `bp ls`"));
    }
    let disks = devs
        .iter()
        .map(|d| {
            DiskNode::Member(Member {
                model: None,
                serial: None,
                by_id: None,
                name: format!("/dev/{d}"),
                disk: None,
                device: Some(d.clone()),
                size: m.block.devs.get(d).map(|x| x.size),
                state: "device".into(),
                health: Health::Ok,
            })
        })
        .collect();
    Ok(Array {
        uuid: None,
        name: name.into(),
        backends: vec![Backend::Btrfs],
        layers: vec![],
        layout: format!("{} device", devs.len()),
        size: None,
        used: None,
        health: Health::Ok,
        problems: vec![],
        last_scrub: None,
        last_scrub_time: None,
        scrub_errors: None,
        last_sync_time: None,
        fragmentation: None,
        mountpoint: None,
        device: None,
        disks,
        volumes: vec![],
    })
}

/// Kernel names of the devices the filesystem lives on.
/// (devid, size btrfs uses, path) per device, from `btrfs filesystem show --raw`. A
/// missing device has a path that doesn't start with `/`.
pub fn devids(c: &Ctx, mount: &str) -> Vec<(u64, u64, String)> {
    c.read(&["btrfs", "filesystem", "show", "--raw", mount])
        .map(|t| parse_devids(&t))
        .unwrap_or_default()
}

fn parse_devids(text: &str) -> Vec<(u64, u64, String)> {
    text.lines()
        .filter_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            if w.first() != Some(&"devid") {
                return None;
            }
            let id = w.get(1)?.parse().ok()?;
            let at = |k: &str| w.iter().position(|x| *x == k);
            let size = at("size")
                .and_then(|i| w.get(i + 1)?.parse().ok())
                .unwrap_or(0);
            let path = at("path").map(|i| w[i + 1..].join(" ")).unwrap_or_default();
            let path = if path.contains("<missing") || path.ends_with("MISSING") {
                "missing".to_string()
            } else {
                path
            };
            Some((id, size, path))
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn plan_replace(
    c: &Ctx,
    m: &Machine,
    a: &Array,
    mp: &str,
    ids: &[(u64, u64, String)],
    old: &str,
    new: &str,
    force: bool,
) -> Result<Plan, String> {
    let (src, label, size) = if old == "missing" {
        let Some((id, size, _)) = ids.iter().find(|(_, _, p)| !p.starts_with('/')) else {
            return Err(format!("btrfs {} has no missing device", a.name));
        };
        (id.to_string(), format!("missing devid {id}"), *size)
    } else {
        let d = safety::resolve(m, c.host, old)?;
        let Some((_, size, _)) = ids
            .iter()
            .find(|(_, _, p)| p.rsplit('/').next() == Some(d.kname.as_str()))
        else {
            return Err(format!("{} is not a device of btrfs {}", d.kname, a.name));
        };
        (format!("/dev/{}", d.kname), d.kname.clone(), *size)
    };
    let checked = safety::check_new(m, c.host, &[new.to_string()], force)?;
    let d = &checked.devices[0];
    if d.size < size {
        return Err(format!(
            "{} ({}) is smaller than {label} ({}): the new device must be at least as big",
            d.kname,
            crate::render::size(d.size),
            crate::render::size(size)
        ));
    }
    let mut p = Plan::new(format!(
        "replace {label} with {} in btrfs {}",
        d.kname, a.name
    ));
    p.warnings = checked.warnings.clone();
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    // -r: read from the old device only when no other copy exists (it may be failing).
    let mut argv = vec!["btrfs", "replace", "start"];
    if old != "missing" {
        argv.push("-r");
    }
    argv.extend([src.as_str(), d.path.as_str(), mp]);
    p.run(&argv);
    p.notes.push(format!(
        "the copy runs in the background: btrfs replace status {mp}{}",
        if d.size > size + size / 50 {
            format!(
                ". {} is bigger; when the copy finishes: bp btrfs resize {}",
                d.kname, a.name
            )
        } else {
            String::new()
        }
    ));
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(d.kname.clone());
    Ok(p)
}

fn member_devs(a: &Array) -> Vec<String> {
    if a.backends.first() != Some(&Backend::Btrfs) {
        return a.device.iter().cloned().collect(); // btrfs on an md array
    }
    let mut out = vec![];
    fn walk(n: &DiskNode, out: &mut Vec<String>) {
        match n {
            DiskNode::Group { children, .. } => children.iter().for_each(|c| walk(c, out)),
            DiskNode::Member(m) => out.extend(m.device.clone()),
        }
    }
    a.disks.iter().for_each(|n| walk(n, &mut out));
    out
}

fn fs_uuid(c: &Ctx, m: &Machine, a: &Array) -> Result<String, String> {
    let devs = member_devs(a);
    devs.iter()
        .filter_map(|d| m.block.devs.get(d))
        .find(|d| d.fstype.as_deref() == Some("btrfs"))
        .and_then(|d| d.uuid.clone())
        // Without udev lsblk knows no UUID; the kernel lists registered filesystems.
        .or_else(|| {
            c.host.list("/sys/fs/btrfs").into_iter().find(|u| {
                let have = c.host.list(&format!("/sys/fs/btrfs/{u}/devices"));
                devs.iter().any(|d| have.contains(d))
            })
        })
        .ok_or_else(|| format!("can't find the filesystem UUID of {}", a.name))
}

/// Mounts of this filesystem: (mount point, subvol option).
fn mounts(m: &Machine, a: &Array) -> Vec<(String, String)> {
    let devs = member_devs(a);
    m.block
        .mounts
        .iter()
        .filter(|mt| mt.fstype == "btrfs" && mt.dev.as_ref().is_some_and(|d| devs.contains(d)))
        .map(|mt| {
            (
                mt.target.clone(),
                mt.option("subvol").unwrap_or("/").to_string(),
            )
        })
        .collect()
}

fn any_mount(m: &Machine, a: &Array) -> Result<String, String> {
    mounts(m, a)
        .into_iter()
        .next()
        .map(|(t, _)| t)
        .ok_or_else(|| {
            format!(
                "{} isn't mounted; mount it first: bp btrfs mount {} PATH",
                a.name, a.name
            )
        })
}

/// Run `steps` with the top level of the filesystem at hand: an existing top-level
/// mount, or a temporary one under /run/blockplane.
fn with_top_level(
    p: &mut Plan,
    m: &Machine,
    a: &Array,
    uuid: &str,
    f: impl FnOnce(&mut Plan, &str),
) {
    if let Some((t, _)) = mounts(m, a).into_iter().find(|(_, s)| s == "/") {
        f(p, &t);
        return;
    }
    let tmp = format!("/run/blockplane/btrfs-{uuid}");
    p.push(Step::Mkdir { path: tmp.clone() });
    p.run(&["mount", "-o", "subvolid=5", &format!("UUID={uuid}"), &tmp]);
    f(p, &tmp);
    p.run(&["umount", &tmp]);
}

fn valid_subvol(name: &str) -> Result<&str, String> {
    let n = name.trim_matches('/');
    if n.is_empty()
        || n.split('/').any(|x| x == ".." || x == ".")
        || n.contains(char::is_whitespace)
    {
        return Err(format!("bad subvolume name {name}"));
    }
    Ok(n)
}

fn plan_create(c: &Ctx, m: &Machine, a: &Create) -> Result<Plan, String> {
    let label = a.label.as_deref().ok_or("no label given (-L)")?;
    let multi = a.devices.len() > 1;
    let data = a
        .data
        .clone()
        .unwrap_or_else(|| if multi { "raid1" } else { "single" }.into());
    let meta = a
        .metadata
        .clone()
        .unwrap_or_else(|| if multi { "raid1" } else { "dup" }.into());
    check_profile(&data)?;
    check_profile(&meta)?;
    if label.is_empty() || label.len() > 255 || label.contains(char::is_whitespace) {
        return Err("label must be non-empty, without spaces".into());
    }
    if let Some(mp) = &a.mount {
        check_mountpoint(mp)?;
    }
    let action = format!(
        "create btrfs {} (data {data}, metadata {meta}, {} device{})",
        label,
        a.devices.len(),
        if multi { "s" } else { "" }
    );
    if let Ok(existing) = find(c, m, label) {
        let existing = &existing;
        let mut have = member_devs(existing);
        let mut want: Vec<String> = a
            .devices
            .iter()
            .filter_map(|d| safety::resolve(m, c.host, d).ok().map(|x| x.kname))
            .collect();
        have.sort();
        want.sort();
        if have == want {
            return Ok(Plan::unchanged(action));
        }
        return Err(format!(
            "a btrfs filesystem labelled {} already exists ({})",
            label,
            have.join(", ")
        ));
    }
    let checked = safety::check_new(m, c.host, &a.devices, a.force)?;
    let mut p = Plan::new(action);
    p.warnings = checked.warnings.clone();
    if data == "raid5" || data == "raid6" || meta == "raid5" || meta == "raid6" {
        p.warn("btrfs raid5/6 still has a write hole; upstream advises against it for metadata");
    }
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    // bp picks the UUID so the fstab line can be written before mkfs runs.
    let uuid = super::new_uuid(c.host)?;
    let mut argv: Vec<String> = vec![
        "mkfs.btrfs".into(),
        "-L".into(),
        label.to_string(),
        "-U".into(),
        uuid.clone(),
        "-d".into(),
        data,
        "-m".into(),
        meta,
    ];
    argv.extend(checked.devices.iter().map(|d| d.path.clone()));
    p.run(&argv);
    if let Some(mp) = &a.mount {
        let late = checked
            .devices
            .iter()
            .any(|d| super::luks::unlocks_late(c, m, &d.kname));
        mount_steps(c, &mut p, &uuid, mp, None, true, late);
    }
    p.destroys = a
        .devices
        .iter()
        .map(|d| format!("everything on {d}"))
        .collect();
    p.confirm_word = Some(label.to_string());
    Ok(p)
}

/// mkdir, fstab line by UUID, mount.
/// `late`: the filesystem sits on a LUKS volume that waits for `bp luks open`, so
/// the fstab line is `noauto,nofail` (boot never waits; `bp luks open` mounts it).
fn mount_steps(
    c: &Ctx,
    p: &mut Plan,
    uuid: &str,
    mp: &str,
    subvol: Option<&str>,
    fstab: bool,
    late: bool,
) {
    let mut opts = "defaults,noatime".to_string();
    if let Some(s) = subvol {
        opts.push_str(&format!(",subvol={s}"));
    }
    if late && fstab {
        opts.push_str(",noauto,nofail");
        p.notes.push(format!(
            "{mp} is on a LUKS volume that isn't unlocked at boot: noauto,nofail, and bp luks open mounts it"
        ));
    }
    p.push(Step::Mkdir { path: mp.into() });
    if fstab {
        p.push(Step::AppendLine {
            path: "/etc/fstab".into(),
            line: format!("UUID={uuid} {mp} btrfs {opts} 0 0"),
        });
        if super::systemd_running(c.host) {
            p.run(&["systemctl", "daemon-reload"]);
        }
        p.run(&["mount", mp]);
    } else {
        p.run(&["mount", "-o", &opts, &format!("UUID={uuid}"), mp]);
    }
}

fn plan_mount(
    c: &Ctx,
    m: &Machine,
    array: &str,
    path: &str,
    subvol: Option<&str>,
    fstab: bool,
) -> Result<Plan, String> {
    let a = &find(c, m, array)?;
    check_mountpoint(path)?;
    let subvol = subvol.map(valid_subvol).transpose()?;
    let uuid = fs_uuid(c, m, a)?;
    let what = subvol
        .map(|s| format!("{}/{s}", a.name))
        .unwrap_or_else(|| a.name.clone());
    let action = format!("mount btrfs {what} at {path}");
    if m.block.mounts.iter().any(|mt| mt.target == path) {
        let ours = mounts(m, a)
            .into_iter()
            .any(|(t, s)| t == path && s.trim_start_matches('/') == subvol.unwrap_or(""));
        return if ours {
            Ok(Plan::unchanged(action))
        } else {
            Err(format!("something else is mounted at {path}"))
        };
    }
    // bp unmounted it earlier: move that line rather than add a second one.
    let key = Some((format!("UUID={uuid}"), subvol.unwrap_or("").to_string()));
    let parked = c
        .host
        .read("/etc/fstab")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.strip_prefix(crate::plan::UNMOUNTED))
        .find(|r| crate::plan::fstab_key(r) == key)
        .and_then(|r| r.split_whitespace().nth(1).map(String::from));
    if let (Some(old), true) = (parked, fstab) {
        return if old.trim_end_matches('/') == path.trim_end_matches('/') {
            super::format::plan_volume_mount(c, m, path)
        } else {
            super::format::plan_volume_move(c, m, &old, path)
        };
    }
    let mut p = Plan::new(action);
    let late = member_devs(a)
        .iter()
        .any(|d| super::luks::unlocks_late(c, m, d));
    mount_steps(c, &mut p, &uuid, path, subvol, fstab, late);
    Ok(p)
}

fn plan_subvol_create(
    c: &Ctx,
    m: &Machine,
    array: &str,
    name: &str,
    mount: Option<&str>,
) -> Result<Plan, String> {
    let a = &find(c, m, array)?;
    let name = valid_subvol(name)?;
    if let Some(mp) = mount {
        check_mountpoint(mp)?;
    }
    let uuid = fs_uuid(c, m, a)?;
    // Already there? `btrfs subvolume list` on any mount shows paths from the top.
    if let Some((mp, _)) = mounts(m, a).into_iter().next() {
        if let Ok(out) = c.read(&["btrfs", "subvolume", "list", &mp]) {
            if out
                .lines()
                .any(|l| l.split_whitespace().last() == Some(name))
            {
                return Ok(Plan::unchanged(format!(
                    "create subvolume {name} on btrfs {}",
                    a.name
                )));
            }
        }
    }
    let mut p = Plan::new(format!("create subvolume {name} on btrfs {}", a.name));
    with_top_level(&mut p, m, a, &uuid, |p, top| {
        p.run(&["btrfs", "subvolume", "create", &format!("{top}/{name}")]);
    });
    if let Some(mp) = mount {
        let late = member_devs(a)
            .iter()
            .any(|d| super::luks::unlocks_late(c, m, d));
        mount_steps(c, &mut p, &uuid, mp, Some(name), true, late);
    }
    Ok(p)
}

fn plan_subvol_delete(c: &Ctx, m: &Machine, array: &str, name: &str) -> Result<Plan, String> {
    let a = &find(c, m, array)?;
    let name = valid_subvol(name)?;
    let uuid = fs_uuid(c, m, a)?;
    let mut p = Plan::new(format!("delete subvolume {name} on btrfs {}", a.name));
    // Mounted: unmounted first; a busy mount fails the umount, so
    // nothing is deleted. Never forced or lazy.
    let under = |s: &str| {
        let s = s.trim_matches('/');
        s == name || s.starts_with(&format!("{name}/"))
    };
    let mut targets: Vec<String> = mounts(m, a)
        .into_iter()
        .filter(|(_, s)| under(s))
        .map(|(t, _)| t)
        .collect();
    // Subvolumes inside it (its .snapshots and bp's snapshots, a subvolume made in
    // a folder of it): Btrfs refuses to delete one that still holds others
    // ("Directory not empty"), so they go first, innermost first.
    let mut nested: Vec<String> = any_mount(m, a)
        .ok()
        .and_then(|mp| {
            c.host
                .run_root(&["btrfs", "subvolume", "list", "-a", &mp])
                .filter(|o| o.ok)
        })
        .map(|o| {
            o.stdout
                .lines()
                .filter_map(|l| {
                    let f: Vec<&str> = l.split_whitespace().collect();
                    let i = f.iter().position(|w| *w == "path")?;
                    let path = f[i + 1..].join(" ");
                    let path = path.trim_start_matches("<FS_TREE>/").to_string();
                    path.starts_with(&format!("{name}/")).then_some(path)
                })
                .collect()
        })
        .unwrap_or_default();
    nested.sort_by_key(|n| std::cmp::Reverse(n.matches('/').count()));
    targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
    for t in &targets {
        let users = super::format::users_of(t);
        if !users.is_empty() {
            p.warn(format!(
                "{t} is in use by {}; the unmount fails and nothing is deleted",
                users.join(", ")
            ));
        }
        p.run(&["umount", t]);
    }
    with_top_level(&mut p, m, a, &uuid, |p, top| {
        for n in &nested {
            p.run(&["btrfs", "subvolume", "delete", &format!("{top}/{n}")]);
        }
        p.run(&["btrfs", "subvolume", "delete", &format!("{top}/{name}")]);
    });
    // fstab lines that mount it would fail at boot.
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    for l in fstab.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() >= 4
            && f[0] == format!("UUID={uuid}")
            && f[3]
                .split(',')
                .any(|o| o.strip_prefix("subvol=").is_some_and(under))
        {
            p.push(Step::RemoveLines {
                path: "/etc/fstab".into(),
                field: f[1].to_string(),
            });
        }
    }
    p.destroys.push(format!("subvolume {name} and its files"));
    // .snapshots is bp's own container: its snapshots are counted, not it.
    let container = format!("{name}/.snapshots");
    let shown: Vec<&String> = nested.iter().filter(|n| **n != container).collect();
    if !shown.is_empty() {
        let snaps = shown
            .iter()
            .filter(|n| n.starts_with(&format!("{container}/")))
            .count();
        let mut what = vec![];
        if snaps > 0 {
            what.push(format!(
                "{snaps} snapshot{}",
                if snaps == 1 { "" } else { "s" }
            ));
        }
        let k = shown.len() - snaps;
        if k > 0 {
            what.push(format!(
                "{k} subvolume{} inside it",
                if k == 1 { "" } else { "s" }
            ));
        }
        p.destroys.push(format!("{}:", what.join(", ")));
        for n in shown.iter().rev() {
            p.destroys.push(format!("  {n}"));
        }
    }
    for t in &targets {
        p.destroys.push(format!(
            "the mount at {t} (unmounted, its fstab line removed)"
        ));
    }
    p.confirm_word = Some(name.to_string());
    Ok(p)
}

fn plan_destroy(
    c: &Ctx,
    m: &Machine,
    name: &str,
    recursive: bool,
    keep_labels: bool,
) -> Result<Plan, String> {
    let a = &find(c, m, name)?;
    let uuid = fs_uuid(c, m, a)?;
    let mut p = Plan::new(format!("destroy btrfs {}", a.name));
    // Deepest mount first, so nested subvolume mounts come off before their parent.
    let mut targets: Vec<String> = mounts(m, a).into_iter().map(|(t, _)| t).collect();
    targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
    targets.dedup();
    for t in &targets {
        p.run(&["umount", t]);
    }
    p.push(Step::RemoveLines {
        path: "/etc/fstab".into(),
        field: format!("UUID={uuid}"),
    });
    if super::systemd_running(c.host) {
        p.run(&["systemctl", "daemon-reload"]);
    }
    let devs = member_devs(a);
    if keep_labels {
        p.warn("--keep-labels: the filesystem stays on its devices; mount it again to get it back");
    } else {
        for d in &devs {
            p.run(&["wipefs", "-a", &safety::stable_path(m, c.host, d)]);
        }
        p.destroys.push(format!(
            "btrfs {} ({}{})",
            a.name,
            devs.join(", "),
            a.used
                .map(|u| format!(", {} used", crate::render::size(u)))
                .unwrap_or_default()
        ));
        // The top level ("/") is the filesystem itself, not a volume on it.
        let items: Vec<super::Content> = a
            .volumes
            .iter()
            .filter(|v| v.name != "/")
            .map(super::Content::of)
            .collect();
        super::guard_contents(c, &mut p, &a.name, &items, recursive)?;
        p.confirm_word = Some(a.name.clone());
    }
    if a.backends.first() == Some(&Backend::Mdadm) {
        p.warn(format!(
            "the md array under it stays; free its disks with: bp mdadm destroy {}",
            a.name
        ));
    }
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FixtureHost;
    use crate::plan::Exec;

    fn fixture() -> FixtureHost {
        FixtureHost::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mixed"))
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

    #[test]
    fn create_plan() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        let a = Create {
            devices: vec!["sdf".into(), "sdg".into()],
            label: Some("media".into()),
            data: None,
            metadata: None,
            mount: Some("/srv/media".into()),
            force: true,
        };
        let text = plan_create(&c, &m, &a).unwrap().render();
        let uuid = "0b9a6d8e-1c51-4f0b-9d9e-5a7c3e2f1a00";
        assert!(
            text.starts_with("create btrfs media (data raid1, metadata raid1, 2 devices)"),
            "{text}"
        );
        assert!(text.contains(&format!("$ mkfs.btrfs -L media -U {uuid} -d raid1 -m raid1 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000009 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010")), "{text}");
        assert!(
            text.contains(&format!(
                "$ add to /etc/fstab: UUID={uuid} /srv/media btrfs defaults,noatime 0 0"
            )),
            "{text}"
        );
        assert!(text.contains("$ mount /srv/media"), "{text}");
    }

    #[test]
    fn subvolumes() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        // btrfs on md "data": only subvolumes are mounted, so a temporary top-level mount.
        let text = plan_subvol_create(&c, &m, "data", "@media", Some("/srv/media"))
            .unwrap()
            .render();
        assert!(
            text.contains("$ mount -o subvolid=5 UUID=aaaa-md0 /run/blockplane/btrfs-aaaa-md0"),
            "{text}"
        );
        assert!(
            text.contains("$ btrfs subvolume create /run/blockplane/btrfs-aaaa-md0/@media"),
            "{text}"
        );
        assert!(
            text.contains("UUID=aaaa-md0 /srv/media btrfs defaults,noatime,subvol=@media 0 0"),
            "{text}"
        );
        // "backup" has its top level mounted at /backup.
        let text = plan_subvol_create(&c, &m, "backup", "daily", None)
            .unwrap()
            .render();
        assert!(
            text.contains("$ btrfs subvolume create /backup/daily"),
            "{text}"
        );
        // Mounted: unmounted first, then deleted.
        let plan = plan_subvol_delete(&c, &m, "data", "@data").unwrap();
        let text = plan.render();
        // What it holds goes first, innermost first, the .snapshots container after
        // its snapshots; the window counts the snapshots, not the container.
        let at = |x: &str| text.find(x).unwrap_or_else(|| panic!("{x}: {text}"));
        let del =
            |x: &str| format!("$ btrfs subvolume delete /run/blockplane/btrfs-aaaa-md0/{x}\n");
        assert!(
            at(&del("@data/.snapshots/bp-manual-20261215T030000Z")) < at(&del("@data/.snapshots"))
        );
        assert!(at(&del("@data/.snapshots")) < at(&del("@data")));
        assert!(at(&del("@data/nested")) < at(&del("@data")));
        assert!(
            plan.destroys
                .contains(&"1 snapshot, 1 subvolume inside it:".to_string()),
            "{:?}",
            plan.destroys
        );
        assert!(!plan.destroys.iter().any(|d| d.trim() == "@data/.snapshots"));
        assert!(
            text.find("$ umount /srv/data\n") < text.find("$ btrfs subvolume delete"),
            "{text}"
        );
        assert!(valid_subvol("../x").is_err());
    }

    #[test]
    fn mount_existing() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        assert!(
            !plan_mount(&c, &m, "data", "/srv/data", Some("@data"), true)
                .unwrap()
                .changed
        );
        assert!(plan_mount(&c, &m, "data", "/tank", None, true).is_err());
    }
}

#[cfg(test)]
mod devid_tests {
    use super::parse_devids;

    #[test]
    fn devids() {
        let t = "Label: 'data'  uuid: 1234
\tTotal devices 3 FS bytes used 1048576
\tdevid    1 size 536870912 used 1000 path /dev/loop3
\tdevid    2 size 536870912 used 1000 path /dev/mapper/crypt-b
\tdevid    3 size 0 used 0 path <missing disk>
";
        assert_eq!(
            parse_devids(t),
            vec![
                (1, 536870912, "/dev/loop3".to_string()),
                (2, 536870912, "/dev/mapper/crypt-b".to_string()),
                (3, 0, "missing".to_string())
            ]
        );
    }
}
