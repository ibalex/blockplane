//! `bp mdadm`: md arrays. bp adds disk safety, stable names and persistence
//! (`mdadm.conf` + initramfs) on top of mdadm.

use clap::{Args, Subcommand};
use serde_json::json;

use super::{Ctx, print_json};
use crate::ask::{self, Fill, Item};
use crate::model::{Array, Backend, DiskNode, Health, JSON_VERSION, Member};
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

#[derive(Subcommand)]
pub enum MdadmCmd {
    /// Create an array: `bp mdadm create data --level 5 sdb sdc sdd`
    #[command(after_help = "Examples:
  bp mdadm create data --level 1 sdb sdc               mirror
  bp mdadm create data --level 5 sdb sdc sdd           single parity
  bp mdadm create data --level 6 sdb sdc sdd sde       double parity
  bp mdadm create data --level 10 sdb sdc sdd sde      striped mirrors
  bp mdadm create data --level 5 sdb sdc sdd --spare sde
Then put a filesystem on it: bp btrfs create data -L data --mount /srv/data")]
    Create(Create),
    /// List md arrays
    Ls,
    /// mdadm --detail, or the array as JSON
    Detail { array: Option<String> },
    /// Add a device: it replaces a missing member, or becomes a spare
    Add {
        array: Option<String>,
        device: Option<String>,
        /// Wipe old signatures on the device
        #[arg(long)]
        force: bool,
    },
    /// Mark a member as failed (before replacing it)
    Fail {
        array: Option<String>,
        device: Option<String>,
        /// Allow it even when the array is already degraded
        #[arg(long)]
        force: bool,
    },
    /// Remove a failed or spare member from the array
    Remove {
        array: Option<String>,
        device: Option<String>,
        /// Keep its md superblock (so it can be re-added quickly); by default bp
        /// erases it so the disk comes back free
        #[arg(long)]
        keep_label: bool,
    },
    /// Swap a member for a new disk. A working member is copied first (mdadm
    /// --replace), so the array never runs without redundancy
    Replace {
        array: Option<String>,
        /// The member to replace (left out: picked)
        old: Option<String>,
        /// The new disk (left out: picked from the free disks)
        new: Option<String>,
        /// Wipe old signatures on the new disk
        #[arg(long)]
        force: bool,
    },
    /// Reshape: more devices, another RAID level, or the full size of bigger disks;
    /// then grow the filesystem on it
    #[command(after_help = "Examples:
  bp mdadm add data sdf; bp mdadm grow data --raid-devices 4    a 4th disk in a raid5
  bp mdadm add data sdf; bp mdadm grow data --level 6           raid5 -> raid6 (uses the spare)
  bp mdadm grow data --max-size        after replacing every member with a bigger disk
  bp mdadm grow data --filesystem      after a reshape finished: grow what is on the array")]
    Grow(Grow),
    /// Stop (deactivate) an array; its data stays on the disks
    Stop { array: Option<String> },
    /// Start an array from mdadm.conf (all of them without a name)
    Assemble { array: Option<String> },
    /// Stop an array, erase its md superblocks and forget it in mdadm.conf
    Destroy {
        array: Option<String>,
        /// Also destroy what is on it (filesystem, subvolumes, LVs; needed without a
        /// terminal)
        #[arg(short, long)]
        recursive: bool,
    },
}

#[derive(Args)]
pub struct Create {
    /// Array name (left out: asked)
    pub name: Option<String>,
    /// RAID level: 0, 1, 4, 5, 6, 10 or linear (left out: picked from a list)
    #[arg(short, long)]
    pub level: Option<String>,
    /// Member devices (left out: picked from the free disks)
    pub devices: Vec<String>,
    /// Hot spare (repeatable)
    #[arg(long, value_name = "DEVICE")]
    pub spare: Vec<String>,
    /// Chunk size in KiB (mdadm's default otherwise)
    #[arg(long)]
    pub chunk: Option<u32>,
    /// Wipe old signatures on the devices (never touches devices in use)
    #[arg(long)]
    pub force: bool,
}

#[derive(Args)]
pub struct Grow {
    pub array: Option<String>,
    /// New number of active devices (add the new ones with `bp mdadm add` first)
    #[arg(long)]
    pub raid_devices: Option<u32>,
    /// New RAID level: 0, 1, 4, 5, 6 or 10 (a step mdadm supports, such as 1 -> 5 or
    /// 5 -> 6)
    #[arg(long)]
    pub level: Option<String>,
    /// Use all the space of the members (after replacing them with bigger ones)
    #[arg(long, conflicts_with_all = ["raid_devices", "level"])]
    pub max_size: bool,
    /// Only grow the filesystem (or LVM PV, LUKS) on the array, after a reshape finished
    #[arg(long, conflicts_with_all = ["raid_devices", "level", "max_size"])]
    pub filesystem: bool,
    /// File for mdadm's critical-section backup, if mdadm asks for one (not on the
    /// array itself)
    #[arg(long)]
    pub backup_file: Option<String>,
}

pub fn run(c: &Ctx, cmd: &MdadmCmd) -> Result<u8, String> {
    c.require("mdadm")?;
    let m = c.machine();
    match cmd {
        MdadmCmd::Create(a) => {
            let a = &fill_create(c, &m, a)?;
            let name = a.name.clone().unwrap_or_default();
            c.execute_and_show(&plan_create(c, &m, a)?, Backend::Mdadm, &name)
        }
        // Same tables as `bp ls`; `bp ls --tree NAME` shows one array as a tree.
        MdadmCmd::Ls => super::backend_ls(c, Backend::Mdadm, "ARRAYS", "VOLUMES"),
        MdadmCmd::Detail { array } => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, array)?)?;
            f.done();
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "array": a}));
            } else {
                print!("{}", c.read(&["mdadm", "--detail", &dev_path(c, &m, a)])?);
            }
            Ok(0)
        }
        MdadmCmd::Add {
            array,
            device,
            force,
        } => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, array)?)?;
            let device = &f.pick(
                device,
                "device",
                "free disks to add",
                ask::free_disks(&m),
                None,
            )?;
            f.done();
            // A disk taken out of this array (bp disk offline) still has its label:
            // it goes back as it is (mdadm resyncs only what changed when the array
            // has a bitmap), nothing to wipe.
            let own = safety::resolve(&m, c.host, device).is_ok_and(|d| {
                m.block.devs.get(&d.kname).is_some_and(|x| {
                    x.fstype.as_deref() == Some("linux_raid_member")
                        && x.label
                            .as_deref()
                            .is_some_and(|l| l.rsplit(':').next() == Some(a.name.as_str()))
                })
            });
            let mut checked =
                safety::check_new(&m, c.host, std::slice::from_ref(device), *force || own)?;
            if own {
                checked.wipe.clear();
                checked
                    .warnings
                    .retain(|w| !w.starts_with("wipes old signatures"));
            }
            let d = &checked.devices[0];
            let role = if a.health == Health::Ok {
                "spare"
            } else {
                "replacement"
            };
            let mut p = Plan::new(format!("add {} to md array {} as {role}", d.kname, a.name));
            p.warnings = checked.warnings.clone();
            for w in &checked.wipe {
                p.run(&["wipefs", "-a", w]);
            }
            p.run(&["mdadm", "--add", &dev_path(c, &m, a), &d.path]);
            if role == "replacement" {
                p.warn("the array rebuilds onto it; follow with `bp ls` or cat /proc/mdstat");
            }
            p.destroys.push(format!("everything on {}", d.kname));
            p.confirm_word = Some(d.kname.clone());
            c.execute_and_show(&p, Backend::Mdadm, &a.name)
        }
        MdadmCmd::Fail {
            array,
            device,
            force,
        } => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, array)?)?;
            let device = &f.pick(
                device,
                "device",
                &format!("members of {}", a.name),
                member_items(a, |s| s != "faulty"),
                None,
            )?;
            f.done();
            let mb = member(c, &m, a, device)?;
            let dev = mb.device.clone().unwrap_or_default();
            if mb.state == "faulty" {
                return c.execute(&Plan::unchanged(format!(
                    "fail {dev} in {} (already failed)",
                    a.name
                )));
            }
            if a.health != Health::Ok && !force {
                return Err(format!(
                    "{} is already {}; failing another member can lose the array (--force to do it anyway)",
                    a.name,
                    a.health.as_str()
                ));
            }
            let mut p = Plan::new(format!("mark {dev} failed in md array {}", a.name));
            p.run(&[
                "mdadm",
                "--fail",
                &dev_path(c, &m, a),
                &format!("/dev/{dev}"),
            ]);
            p.warn(format!(
                "{} runs without this member until it is replaced",
                a.name
            ));
            c.execute_and_show(&p, Backend::Mdadm, &a.name)
        }
        MdadmCmd::Remove {
            array,
            device,
            keep_label,
        } => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, array)?)?;
            let removable = member_items(a, |s| s == "faulty" || s == "spare");
            if device.is_none() && removable.is_empty() {
                return Err(format!(
                    "{} has no failed or spare members; only those can be removed. \
                     To take out an active disk, fail it first: bp mdadm fail {} DEVICE",
                    a.name, a.name
                ));
            }
            let device = &f.pick(
                device,
                "device",
                &format!("failed and spare members of {}", a.name),
                removable,
                None,
            )?;
            f.done();
            let mb = member(c, &m, a, device)?;
            let dev = mb.device.clone().unwrap_or_default();
            if mb.state != "faulty" && mb.state != "spare" {
                return Err(format!(
                    "{dev} is an active member ({}); fail it first: bp mdadm fail {} {dev}",
                    mb.state, a.name
                ));
            }
            let mut p = Plan::new(format!("remove {dev} from md array {}", a.name));
            p.run(&[
                "mdadm",
                "--remove",
                &dev_path(c, &m, a),
                &format!("/dev/{dev}"),
            ]);
            if !keep_label {
                p.run(&["mdadm", "--zero-superblock", &format!("/dev/{dev}")]);
            }
            c.execute_and_show(&p, Backend::Mdadm, &a.name)
        }
        MdadmCmd::Replace {
            array,
            old,
            new,
            force,
        } => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, array)?)?;
            let old = &f.pick(
                old,
                "member",
                &format!("members of {}", a.name),
                member_items(a, |s| s != "spare"),
                None,
            )?;
            let new = &f.pick(new, "disk", "new disk", ask::free_disks(&m), None)?;
            f.done();
            let p = plan_replace(c, &m, a, old, new, *force)?;
            c.execute_and_show(&p, Backend::Mdadm, &a.name)
        }
        MdadmCmd::Grow(g) => {
            let mut f = Fill::new(c);
            let a = find(&m, &pick_array(&mut f, &m, &g.array)?)?;
            f.done();
            c.execute_and_show(&plan_grow(c, &m, a, g)?, Backend::Mdadm, &a.name)
        }
        MdadmCmd::Stop { array } => {
            let mut f = Fill::new(c);
            let array = &pick_array(&mut f, &m, array)?;
            f.done();
            let Ok(a) = find(&m, array) else {
                return c.execute(&Plan::unchanged(format!(
                    "stop md array {array} (not running)"
                )));
            };
            refuse_in_use(&m, a)?;
            let mut p = Plan::new(format!("stop md array {}", a.name));
            p.run(&["mdadm", "--stop", &dev_path(c, &m, a)]);
            c.execute(&p)
        }
        MdadmCmd::Assemble { array } => {
            let mut p;
            match array {
                None => {
                    p = Plan::new("assemble every md array in mdadm.conf");
                    p.run(&["mdadm", "--assemble", "--scan"]);
                }
                Some(n) => {
                    if find(&m, n).is_ok() {
                        return c.execute(&Plan::unchanged(format!(
                            "assemble md array {n} (already running)"
                        )));
                    }
                    p = Plan::new(format!("assemble md array {n}"));
                    p.run(&["mdadm", "--assemble", &format!("/dev/md/{n}")]);
                }
            }
            c.execute(&p)
        }
        MdadmCmd::Destroy { array, recursive } => {
            let mut f = Fill::new(c);
            let array = pick_array(&mut f, &m, array)?;
            f.done();
            c.execute(&plan_destroy(c, &m, &array, *recursive)?)
        }
    }
}

/// The array as given, or picked from the running md arrays.
fn pick_array(f: &mut Fill, m: &Machine, given: &Option<String>) -> Result<String, String> {
    let rows: Vec<Vec<String>> = md_arrays(m)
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
    f.pick(given, "array", "md arrays", ask::rows(rows), None)
}

/// Members of an array whose state passes `keep`, for picking.
fn member_items(a: &Array, keep: impl Fn(&str) -> bool) -> Vec<Item> {
    let rows: Vec<Vec<String>> = members(a)
        .into_iter()
        .filter(|mb| mb.device.is_some() && keep(&mb.state))
        .map(|mb| {
            vec![
                mb.device.clone().unwrap_or_default(),
                mb.state.clone(),
                mb.disk.clone().unwrap_or_default(),
            ]
        })
        .collect();
    ask::rows(rows)
}

/// `bp mdadm create` with what was left out asked: name, level, devices.
fn fill_create(c: &Ctx, m: &Machine, a: &Create) -> Result<Create, String> {
    let mut f = Fill::new(c);
    let name = f.text(
        &a.name,
        "array name",
        "Name of the new array",
        Some("data"),
        None,
    )?;
    let levels = [
        ("1", "mirror, 2+ devices"),
        ("5", "single parity, 3+ devices"),
        ("6", "double parity, 4+ devices"),
        ("10", "striped mirrors, 2+ devices"),
        ("0", "stripe, no redundancy, 2+ devices"),
        ("4", "dedicated parity disk, 3+ devices"),
        ("linear", "concatenated, no redundancy, 2+ devices"),
    ];
    let items = ask::rows(
        levels
            .iter()
            .map(|(l, d)| vec![l.to_string(), d.to_string()])
            .collect(),
    );
    let level = f.pick(&a.level, "level", "RAID level", items, Some("--level"))?;
    let min = min_devices(level.trim_start_matches("raid")).unwrap_or(2);
    let devices = f.pick_many(
        &a.devices,
        "devices",
        &format!("free disks for raid{level} (at least {min})"),
        ask::free_disks(m),
        min,
    )?;
    f.done();
    Ok(Create {
        name: Some(name),
        level: Some(level),
        devices,
        spare: a.spare.clone(),
        chunk: a.chunk,
        force: a.force,
    })
}

fn md_arrays(m: &Machine) -> impl Iterator<Item = &Array> {
    m.inv
        .arrays
        .iter()
        .filter(|a| a.backends.first() == Some(&Backend::Mdadm))
}

/// An md array by name (`data`), kernel name (`md127`) or path.
fn find<'a>(m: &'a Machine, name: &str) -> Result<&'a Array, String> {
    let n = name
        .trim_start_matches("/dev/md/")
        .trim_start_matches("/dev/");
    md_arrays(m)
        .find(|a| a.name == n || a.device.as_deref() == Some(n))
        .ok_or_else(|| format!("no running md array {name}; see `bp mdadm ls`"))
}

fn dev_path(c: &Ctx, m: &Machine, a: &Array) -> String {
    match &a.device {
        Some(d) => safety::stable_path(m, c.host, d),
        None => format!("/dev/md/{}", a.name),
    }
}

fn members(a: &Array) -> Vec<&Member> {
    let mut out = vec![];
    fn walk<'a>(n: &'a DiskNode, out: &mut Vec<&'a Member>) {
        match n {
            DiskNode::Group { children, .. } => children.iter().for_each(|c| walk(c, out)),
            DiskNode::Member(m) => out.push(m),
        }
    }
    a.disks.iter().for_each(|n| walk(n, &mut out));
    out
}

fn member<'a>(c: &Ctx, m: &Machine, a: &'a Array, arg: &str) -> Result<&'a Member, String> {
    let d = safety::resolve(m, c.host, arg)?;
    members(a)
        .into_iter()
        .find(|mb| mb.device.as_deref() == Some(&d.kname) || mb.disk.as_deref() == Some(&d.kname))
        .filter(|mb| mb.device.is_some())
        .ok_or_else(|| format!("{} is not a member of {}", d.kname, a.name))
}

fn level_of(a: &Array) -> String {
    a.layout.split(',').next().unwrap_or("").trim().to_string()
}

fn plan_replace(
    c: &Ctx,
    m: &Machine,
    a: &Array,
    old: &str,
    new: &str,
    force: bool,
) -> Result<Plan, String> {
    let level = level_of(a);
    if matches!(level.as_str(), "raid0" | "linear") {
        return Err(format!(
            "{} is {level}: it has no redundancy, so a member can't be rebuilt onto a new disk. \
             Copy the data off instead (bp disk rescue is planned for this)",
            a.name
        ));
    }
    let mb = member(c, m, a, old)?;
    let olddev = mb.device.clone().unwrap_or_default();
    if mb.state == "spare" {
        return Err(format!(
            "{olddev} is a spare, not in use: remove it with bp mdadm remove {} {olddev}",
            a.name
        ));
    }
    let checked = safety::check_new(m, c.host, &[new.to_string()], force)?;
    let d = &checked.devices[0];
    let need = m.block.devs.get(&olddev).map(|x| x.size).or(mb.size);
    if let Some(need) = need {
        if d.size < need {
            return Err(format!(
                "{} ({}) is smaller than {olddev} ({}): the new disk must be at least as big",
                d.kname,
                crate::render::size(d.size),
                crate::render::size(need)
            ));
        }
    }
    let path = dev_path(c, m, a);
    let mut p = Plan::new(format!(
        "replace {olddev} ({}) with {} in md array {}",
        mb.state, d.kname, a.name
    ));
    p.warnings = checked.warnings.clone();
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let old_path = format!("/dev/{olddev}");
    if mb.state == "faulty" {
        p.run(&["mdadm", "--remove", &path, &old_path]);
        p.run(&["mdadm", "--zero-superblock", &old_path]);
        p.run(&["mdadm", "--add", &path, &d.path]);
        p.notes.push(format!(
            "the array rebuilds onto {} in the background (bp ls, cat /proc/mdstat)",
            d.kname
        ));
    } else {
        p.run(&["mdadm", "--add", &path, &d.path]);
        p.run(&["mdadm", "--replace", &path, &old_path, "--with", &d.path]);
        p.notes.push(format!(
            "{olddev} is copied to {} in the background and stays in use until then; \
             afterwards mdadm marks it failed. Take it out with: bp mdadm remove {} {olddev}",
            d.kname, a.name
        ));
    }
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(d.kname.clone());
    Ok(p)
}

fn plan_grow(c: &Ctx, m: &Machine, a: &Array, g: &Grow) -> Result<Plan, String> {
    let path = dev_path(c, m, a);
    let dev = a.device.clone().unwrap_or_default();
    if g.filesystem {
        let mut p = Plan::new(format!("grow what is on md array {}", a.name));
        if !super::grow_on_top(c, m, &dev, &mut p) {
            return Ok(Plan::unchanged(format!(
                "grow what is on md array {} (no filesystem, PV or LUKS volume on it)",
                a.name
            )));
        }
        return Ok(p);
    }
    if g.max_size {
        let mut p = Plan::new(format!(
            "grow md array {} to the full size of its members",
            a.name
        ));
        p.run(&["mdadm", "--grow", &path, "--size=max"]);
        super::grow_on_top(c, m, &dev, &mut p);
        return Ok(p);
    }
    if g.raid_devices.is_none() && g.level.is_none() {
        return Err("say how: --raid-devices N, --level L, --max-size or --filesystem".into());
    }
    let cur_level = level_of(a);
    let new_level = g
        .level
        .as_deref()
        .map(|l| format!("raid{}", l.trim_start_matches("raid")));
    if let Some(l) = &new_level {
        if !matches!(
            l.as_str(),
            "raid0" | "raid1" | "raid4" | "raid5" | "raid6" | "raid10"
        ) {
            return Err(format!("unknown RAID level {l}"));
        }
    }
    let mb = members(a);
    let active = mb
        .iter()
        .filter(|x| x.state != "spare" && x.state != "faulty")
        .count() as u32;
    let spares = mb.iter().filter(|x| x.state == "spare").count() as u32;
    // raid5 -> raid6 needs a disk for the second parity.
    let n = g
        .raid_devices
        .or(match (cur_level.as_str(), new_level.as_deref()) {
            ("raid5", Some("raid6")) | ("raid4", Some("raid6")) => Some(active + 1),
            _ => None,
        });
    if let Some(n) = n {
        if n > active + spares {
            return Err(format!(
                "{} has {active} active disks and {spares} spare{}; {n} active disks need {} \
                 more. Add them first: bp mdadm add {} DISK",
                a.name,
                if spares == 1 { "" } else { "s" },
                n - active - spares,
                a.name
            ));
        }
    }
    if new_level.as_deref() == Some(cur_level.as_str()) && n.is_none_or(|n| n == active) {
        return Ok(Plan::unchanged(format!(
            "reshape md array {} (already {cur_level} on {active} disks)",
            a.name
        )));
    }
    let mut what = vec![];
    let mut argv = vec!["mdadm".to_string(), "--grow".into(), path.clone()];
    if let Some(l) = &new_level {
        what.push(format!("{cur_level} -> {l}"));
        argv.push(format!("--level={l}"));
    }
    if let Some(n) = n {
        what.push(format!("{active} -> {n} active disks"));
        argv.push(format!("--raid-devices={n}"));
    }
    if let Some(b) = &g.backup_file {
        argv.push(format!("--backup-file={b}"));
    }
    let mut p = Plan::new(format!("reshape md array {}: {}", a.name, what.join(", ")));
    p.run(&argv);
    p.warn("a reshape rewrites the whole array and can take many hours; keep a backup");
    if n.is_some_and(|n| n < active) {
        p.warn("fewer disks means less space: shrink what is on the array first (mdadm refuses otherwise)");
    }
    let gains = n.is_some_and(|n| n > active)
        && new_level.as_deref().unwrap_or(&cur_level) != "raid1"
        && new_level.is_none_or(|l| l == cur_level);
    if gains {
        p.notes.push(format!(
            "the extra space appears when the reshape finishes (cat /proc/mdstat); then: \
             bp mdadm grow {} --filesystem",
            a.name
        ));
    }
    Ok(p)
}

/// Refuse when the array's device is mounted or something is built on it.
fn refuse_in_use(m: &Machine, a: &Array) -> Result<(), String> {
    if let Some(dev) = &a.device {
        let mut uses = vec![];
        if let Some(d) = m.block.devs.get(dev) {
            for k in std::iter::once(dev).chain(d.children.iter()) {
                for mt in m
                    .block
                    .mounts
                    .iter()
                    .filter(|mt| mt.dev.as_deref() == Some(k))
                {
                    uses.push(format!("mounted at {}", mt.target));
                }
                if k != dev {
                    uses.push(format!("holds {k}"));
                }
            }
        }
        if !uses.is_empty() {
            uses.dedup();
            return Err(format!(
                "{} is in use: {}; unmount it first",
                a.name,
                uses.join(", ")
            ));
        }
    }
    Ok(())
}

/// Where this distribution keeps mdadm.conf.
fn conf_path(c: &Ctx) -> &'static str {
    if c.host.read("/etc/mdadm/mdadm.conf").is_some() || !c.host.list("/etc/mdadm").is_empty() {
        "/etc/mdadm/mdadm.conf"
    } else {
        "/etc/mdadm.conf"
    }
}

fn min_devices(level: &str) -> Option<usize> {
    Some(match level {
        "0" | "1" | "10" | "linear" => 2,
        "4" | "5" => 3,
        "6" => 4,
        _ => return None,
    })
}

fn plan_create(c: &Ctx, m: &Machine, a: &Create) -> Result<Plan, String> {
    let name = a.name.as_deref().ok_or("no array name given")?;
    let a_level = a.level.as_deref().ok_or("no --level given")?;
    let level = a_level.trim_start_matches("raid").to_string();
    let min = min_devices(&level).ok_or_else(|| format!("unknown RAID level {}", a_level))?;
    if a.devices.len() < min {
        return Err(format!("raid{level} needs at least {min} devices"));
    }
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return Err(format!(
            "array name may use letters, digits, - and _ only: {}",
            name
        ));
    }
    let lv = if level == "linear" {
        level.clone()
    } else {
        format!("raid{level}")
    };
    let action = format!(
        "create md array {} ({lv}, {} devices)",
        name,
        a.devices.len()
    );
    if let Ok(existing) = find(m, name) {
        let mut have: Vec<String> = members(existing)
            .iter()
            .filter_map(|mb| mb.disk.clone().or(mb.device.clone()))
            .collect();
        let mut want: Vec<String> = a
            .devices
            .iter()
            .chain(&a.spare)
            .filter_map(|d| safety::resolve(m, c.host, d).ok().map(|x| x.kname))
            .collect();
        have.sort();
        want.sort();
        if have == want {
            return Ok(Plan::unchanged(action));
        }
        return Err(format!(
            "md array {} already exists with other devices ({})",
            name,
            have.join(", ")
        ));
    }
    let all: Vec<String> = a.devices.iter().chain(&a.spare).cloned().collect();
    let checked = safety::check_new(m, c.host, &all, a.force)?;
    let mut p = Plan::new(action);
    p.warnings = checked.warnings.clone();
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let path = format!("/dev/md/{}", name);
    let mut argv: Vec<String> = vec![
        "mdadm".into(),
        "--create".into(),
        path.clone(),
        "--run".into(),
        format!("--name={}", name),
        format!("--level={level}"),
        format!("--raid-devices={}", a.devices.len()),
        "--metadata=1.2".into(),
    ];
    if !a.spare.is_empty() {
        argv.push(format!("--spare-devices={}", a.spare.len()));
    }
    if let Some(k) = a.chunk {
        argv.push(format!("--chunk={k}"));
    }
    argv.extend(checked.devices.iter().map(|d| d.path.clone()));
    p.run(&argv);
    persist(c, &mut p, &path);
    if level == "5" && checked.devices.iter().any(|d| d.size >= 4_000_000_000_000) {
        p.warn("raid5 on large disks: a rebuild reads every other disk in full, and one more error loses the array; consider raid6");
    }
    if level == "0" || level == "linear" {
        p.warn(format!(
            "{lv} has no redundancy: one failed disk loses the array"
        ));
    }
    p.destroys = all.iter().map(|d| format!("everything on {d}")).collect();
    p.confirm_word = Some(name.to_string());
    Ok(p)
}

/// Record the array in mdadm.conf and rebuild the initramfs, so it assembles under
/// the same name at boot.
fn persist(c: &Ctx, p: &mut Plan, path: &str) {
    let conf = conf_path(c);
    p.push(Step::AppendOutput {
        path: conf.into(),
        argv: vec![
            "mdadm".into(),
            "--detail".into(),
            "--brief".into(),
            path.into(),
        ],
    });
    match super::initramfs_update(c.host) {
        Some(cmd) => {
            p.run(&cmd);
        }
        None => {
            p.warn("no initramfs tool found (update-initramfs, dracut, mkinitcpio); rebuild it yourself so the array assembles at boot");
        }
    }
}

fn plan_destroy(c: &Ctx, m: &Machine, name: &str, recursive: bool) -> Result<Plan, String> {
    let Ok(a) = find(m, name) else {
        return Ok(Plan::unchanged(format!(
            "destroy md array {name} (not running)"
        )));
    };
    // A filesystem mounted straight from it is unmounted first;
    // anything else on it (LUKS, LVM) still has to go with its own commands.
    let mut direct: Vec<String> = a
        .device
        .as_ref()
        .map(|dev| {
            m.block
                .mounts
                .iter()
                .filter(|mt| mt.dev.as_deref() == Some(dev.as_str()))
                .map(|mt| mt.target.clone())
                .collect()
        })
        .unwrap_or_default();
    let holders = a
        .device
        .as_ref()
        .and_then(|d| m.block.devs.get(d))
        .is_some_and(|d| !d.children.is_empty());
    direct.sort_by_key(|t| std::cmp::Reverse(t.len()));
    if !direct.is_empty() && !holders {
        // the mounts alone: fine
    } else {
        refuse_in_use(m, a)?;
    }
    let mut p = Plan::new(format!("destroy md array {}", a.name));
    for t in &direct {
        let users = super::format::users_of(t);
        if !users.is_empty() {
            p.warn(format!(
                "{t} is in use by {}; the unmount fails and nothing is destroyed",
                users.join(", ")
            ));
        }
        p.run(&["umount", t]);
    }
    let path = dev_path(c, m, a);
    p.run(&["mdadm", "--stop", &path]);
    let devs: Vec<String> = members(a)
        .iter()
        .filter_map(|mb| mb.device.as_ref())
        .map(|d| safety::stable_path(m, c.host, d))
        .collect();
    if !devs.is_empty() {
        let mut argv = vec!["mdadm".to_string(), "--zero-superblock".into()];
        argv.extend(devs);
        p.run(&argv);
    }
    let conf = conf_path(c);
    p.push(Step::RemoveLines {
        path: conf.into(),
        field: format!("/dev/md/{}", a.name),
    });
    // A filesystem on it that fstab still mounts would stop the next boot.
    if let Some(uuid) = a
        .device
        .as_ref()
        .and_then(|d| m.block.devs.get(d))
        .and_then(|d| d.uuid.clone())
    {
        p.push(Step::RemoveLines {
            path: "/etc/fstab".into(),
            field: format!("UUID={uuid}"),
        });
    }
    if let Some(cmd) = super::initramfs_update(c.host) {
        p.run(&cmd);
    }
    p.destroys.push(format!(
        "md array {} and everything on it{}",
        a.name,
        if a.layers.is_empty() {
            String::new()
        } else {
            format!(" ({})", a.layers.join(", "))
        }
    ));
    // What sits on it: its volumes, or else the layers (an empty VG, a filesystem
    // nothing mounts).
    let mut items: Vec<super::Content> = a.volumes.iter().map(super::Content::of).collect();
    if items.is_empty() {
        items = a
            .layers
            .iter()
            .map(|l| super::Content {
                name: format!("{l} on {}", a.name),
                kind: "layer".into(),
                used: None,
            })
            .collect();
    }
    super::guard_contents(c, &mut p, &a.name, &items, recursive)?;
    for t in &direct {
        p.destroys.push(format!(
            "the mount at {t} (unmounted, its fstab line removed)"
        ));
    }
    p.confirm_word = Some(a.name.clone());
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
            name: Some("fast".into()),
            level: Some("raid1".into()),
            devices: vec!["sdf".into(), "sdg".into()],
            spare: vec![],
            chunk: None,
            force: true,
        };
        let text = plan_create(&c, &m, &a).unwrap().render();
        assert!(text.contains("$ mdadm --create /dev/md/fast --run --name=fast --level=1 --raid-devices=2 --metadata=1.2 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000009 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010\n"), "{text}");
        assert!(
            text.contains(
                "$ add to /etc/mdadm.conf: output of `mdadm --detail --brief /dev/md/fast`"
            ),
            "{text}"
        );
        let a = Create {
            level: Some("6".into()),
            ..a
        };
        assert!(plan_create(&c, &m, &a).unwrap_err().contains("at least 4"));
    }

    #[test]
    fn members_and_state() {
        let h = fixture();
        let c = ctx(&h);
        let m = c.machine();
        let a = find(&m, "md0").unwrap();
        assert_eq!(a.name, "data");
        assert_eq!(member(&c, &m, a, "sde").unwrap().state, "faulty");
        assert!(member(&c, &m, a, "sdf").is_err());
        // Mounted straight from it: unmounted first (deepest first), then destroyed.
        let text = plan_destroy(&c, &m, "data", true).unwrap().render();
        let at = |x: &str| text.find(x).unwrap_or_else(|| panic!("{x}: {text}"));
        assert!(at("$ umount /srv/data/.snapshots") < at("$ umount /srv/data\n"));
        assert!(at("$ umount /srv/data\n") < at("$ mdadm --stop"));
        assert!(text.contains("the mount at /srv/data (unmounted"), "{text}");
    }
}
