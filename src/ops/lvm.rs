//! `bp lvm`: volume groups and logical volumes, in LVM's own words. Redundancy comes
//! from mdadm under the VG: bp never makes LVM RAID, and a VG on
//! plain disks gets a no-redundancy warning.

use clap::{Args, Subcommand};
use serde_json::{Value, json};

use super::format::{self, Opts};
use super::{Ctx, print_json};
use crate::ask::{self, Fill, Item};
use crate::model::{Backend, JSON_VERSION};
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

#[derive(Subcommand)]
pub enum LvmCmd {
    /// Volume groups, then their logical volumes
    Ls,
    /// Volume groups: create, extend, reduce, ls, destroy
    #[command(subcommand)]
    Vg(VgCmd),
    /// Logical volumes: create, resize, remove, ls
    #[command(subcommand)]
    Lv(LvCmd),
    /// Physical volumes: ls
    #[command(subcommand)]
    Pv(PvCmd),
    /// Move the data off a PV (before `bp lvm vg reduce`), with progress
    Pvmove {
        /// The PV to empty (left out: picked)
        device: Option<String>,
        /// Where to: one PV of the same VG (default: any with room)
        to: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum VgCmd {
    /// Make a volume group on disks, md arrays or open LUKS volumes
    #[command(
        after_help = "  bp lvm vg create vg0 md0          on an md array: the redundant way
  bp lvm vg create vg0 sdb           one plain disk: no redundancy (warned)
Then: bp lvm lv create vg0 data --size 100G --mount /srv/data"
    )]
    Create {
        /// Name (left out: asked)
        vg: Option<String>,
        /// Devices (left out: picked)
        devices: Vec<String>,
        /// Wipe old signatures on the devices (never touches devices in use)
        #[arg(long)]
        force: bool,
    },
    /// Add devices to a volume group
    Extend {
        vg: Option<String>,
        devices: Vec<String>,
        #[arg(long)]
        force: bool,
    },
    /// Take an empty PV out of a volume group (move its data first: bp lvm pvmove)
    Reduce {
        vg: Option<String>,
        device: Option<String>,
    },
    /// One line per volume group
    Ls,
    /// Remove a volume group: its LVs (unmounted, fstab lines removed), the VG, the PV
    /// labels
    Destroy {
        vg: Option<String>,
        /// Also remove its LVs (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
    },
}

#[derive(Subcommand)]
pub enum LvCmd {
    /// Make a logical volume, optionally with a filesystem and a mount
    #[command(
        after_help = "  bp lvm lv create vg0 data --size 100G --mount /srv/data   XFS, mounted
  bp lvm lv create vg0 data --size 100%FREE --fs ext4
  bp lvm lv create vg0 pool --size 500G --thin-pool         a thin pool
  bp lvm lv create vg0 vm1 --size 50G --thin pool           a thin LV in it"
    )]
    Create(LvCreate),
    /// Grow (or with --shrink, shrink) an LV and the filesystem on it
    Resize {
        /// VG/LV (left out: picked)
        lv: Option<String>,
        /// New size (100G, 2T) or `max` for all free space in the VG
        size: Option<String>,
        /// Allow a smaller size without asking (ext4 or empty LVs only; XFS can only
        /// grow). A mounted ext4 is unmounted, shrunk and mounted again; data past
        /// the new end is lost
        #[arg(long)]
        shrink: bool,
    },
    /// Remove an LV (unmounted and its fstab line removed first)
    Remove {
        /// VG/LV (left out: picked)
        lv: Option<String>,
        /// A thin pool: also remove its thin LVs (needed without a terminal)
        #[arg(short, long)]
        recursive: bool,
    },
    /// One line per LV
    Ls { vg: Option<String> },
}

#[derive(Subcommand)]
pub enum PvCmd {
    /// One line per PV
    Ls,
}

#[derive(Args)]
pub struct LvCreate {
    /// Volume group (left out: picked)
    pub vg: Option<String>,
    /// LV name (left out: asked)
    pub name: Option<String>,
    /// Size: 100G, 2T, or a share like 100%FREE, 50%VG (left out: asked)
    #[arg(short = 'L', long)]
    pub size: Option<String>,
    /// Make a thin pool (no filesystem)
    #[arg(long, conflicts_with_all = ["thin", "fs", "mount"])]
    pub thin_pool: bool,
    /// Make a thin LV in this thin pool; --size is its virtual size
    #[arg(long, value_name = "POOL")]
    pub thin: Option<String>,
    /// Filesystem: xfs, ext4 or btrfs (with --mount alone: xfs)
    #[arg(long, visible_alias = "type")]
    pub fs: Option<String>,
    /// Mount it here and add it to /etc/fstab (nofail)
    #[arg(short, long)]
    pub mount: Option<String>,
}

/// A row of an LVM JSON report (`vgs`, `lvs`, `pvs --reportformat json`).
type Row = serde_json::Map<String, Value>;

fn report(c: &Ctx, cmd: &str, fields: &str, extra: &[&str]) -> Result<Vec<Row>, String> {
    let mut argv = vec![
        cmd,
        "--reportformat",
        "json",
        "--units",
        "b",
        "--nosuffix",
        "-o",
        fields,
    ];
    argv.extend(extra);
    let out = c.read(&argv)?;
    let v: Value = serde_json::from_str(&out).map_err(|e| format!("{cmd}: {e}"))?;
    let key = &cmd[..cmd.len() - 1]; // vgs -> vg
    Ok(v["report"][0][key]
        .as_array()
        .map(|a| a.iter().filter_map(|r| r.as_object().cloned()).collect())
        .unwrap_or_default())
}

fn s<'a>(r: &'a Row, k: &str) -> &'a str {
    r.get(k).and_then(|v| v.as_str()).unwrap_or("").trim()
}

fn n(r: &Row, k: &str) -> u64 {
    s(r, k).parse().unwrap_or(0)
}

fn vgs(c: &Ctx) -> Result<Vec<Row>, String> {
    report(c, "vgs", "vg_name,vg_size,vg_free,pv_count,lv_count", &[])
}

fn lvs(c: &Ctx, vg: Option<&str>) -> Result<Vec<Row>, String> {
    let mut extra = vec![];
    if let Some(v) = vg {
        extra.push(v);
    }
    let rows = report(
        c,
        "lvs",
        "vg_name,lv_name,lv_size,segtype,pool_lv,data_percent,lv_dm_path",
        &extra,
    )?;
    // Hidden LVs ([pool_tdata], ...) aren't listed without -a, but be sure.
    Ok(rows
        .into_iter()
        .filter(|r| !s(r, "lv_name").starts_with('['))
        .collect())
}

fn pvs(c: &Ctx) -> Result<Vec<Row>, String> {
    report(c, "pvs", "pv_name,vg_name,pv_size,pv_free,pv_used", &[])
}

/// The kernel name of an LV's device, from its /dev/mapper path.
fn lv_kname(m: &Machine, dm_path: &str) -> Option<String> {
    let name = dm_path.rsplit('/').next()?;
    m.block
        .devs
        .values()
        .find(|d| d.name == name)
        .map(|d| d.kname.clone())
}

fn vg_items(c: &Ctx) -> Result<Vec<Item>, String> {
    Ok(ask::rows(
        vgs(c)?
            .iter()
            .map(|r| {
                vec![
                    s(r, "vg_name").to_string(),
                    format!("{} free", crate::render::size(n(r, "vg_free"))),
                    format!("{} PV(s), {} LV(s)", s(r, "pv_count"), s(r, "lv_count")),
                ]
            })
            .collect(),
    ))
}

fn lv_items(c: &Ctx) -> Result<Vec<Item>, String> {
    Ok(ask::rows(
        lvs(c, None)?
            .iter()
            .map(|r| {
                vec![
                    format!("{}/{}", s(r, "vg_name"), s(r, "lv_name")),
                    crate::render::size(n(r, "lv_size")),
                    s(r, "segtype").to_string(),
                ]
            })
            .collect(),
    ))
}

fn split_lv(lv: &str) -> Result<(&str, &str), String> {
    lv.split_once('/')
        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
        .ok_or_else(|| format!("give the LV as VG/LV: {lv}"))
}

pub fn run(c: &Ctx, cmd: &LvmCmd) -> Result<u8, String> {
    c.require("vgs")?;
    let m = c.machine();
    match cmd {
        LvmCmd::Ls => super::backend_ls(c, Backend::Lvm, "VOLUME GROUPS", "LOGICAL VOLUMES"),
        LvmCmd::Vg(VgCmd::Ls) => {
            let rows = vgs(c)?;
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "vgs": rows}));
                return Ok(0);
            }
            let mut t = vec![vec![
                "VG".to_string(),
                "SIZE".into(),
                "FREE".into(),
                "PVS".into(),
                "LVS".into(),
            ]];
            for r in &rows {
                t.push(vec![
                    s(r, "vg_name").into(),
                    crate::render::size(n(r, "vg_size")),
                    crate::render::size(n(r, "vg_free")),
                    s(r, "pv_count").into(),
                    s(r, "lv_count").into(),
                ]);
            }
            print!("{}", crate::render::indent(&crate::render::table(&t)));
            Ok(0)
        }
        LvmCmd::Lv(LvCmd::Ls { vg }) => {
            let rows = lvs(c, vg.as_deref())?;
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "lvs": rows}));
                return Ok(0);
            }
            let mut t = vec![vec![
                "VG".to_string(),
                "LV".into(),
                "TYPE".into(),
                "SIZE".into(),
                "POOL".into(),
                "DATA%".into(),
                "FS".into(),
                "MOUNT".into(),
            ]];
            for r in &rows {
                let kname = lv_kname(&m, s(r, "lv_dm_path"));
                let fs = kname
                    .as_ref()
                    .and_then(|k| lv_fs(&m, k))
                    .unwrap_or_else(|| "-".into());
                let mount = kname
                    .and_then(|k| {
                        m.block
                            .mounts
                            .iter()
                            .find(|mt| mt.dev.as_deref() == Some(k.as_str()))
                            .map(|mt| mt.target.clone())
                    })
                    .unwrap_or_else(|| "-".into());
                let dash = |v: &str| {
                    if v.is_empty() {
                        "-".to_string()
                    } else {
                        v.to_string()
                    }
                };
                t.push(vec![
                    s(r, "vg_name").into(),
                    s(r, "lv_name").into(),
                    s(r, "segtype").into(),
                    crate::render::size(n(r, "lv_size")),
                    dash(s(r, "pool_lv")),
                    dash(s(r, "data_percent")),
                    fs,
                    mount,
                ]);
            }
            print!("{}", crate::render::indent(&crate::render::table(&t)));
            Ok(0)
        }
        LvmCmd::Pv(PvCmd::Ls) => {
            let rows = pvs(c)?;
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "pvs": rows}));
                return Ok(0);
            }
            let mut t = vec![vec![
                "VG".to_string(),
                "PV".into(),
                "SIZE".into(),
                "USED".into(),
                "FREE".into(),
            ]];
            for r in &rows {
                t.push(vec![
                    if s(r, "vg_name").is_empty() {
                        "-".into()
                    } else {
                        s(r, "vg_name").to_string()
                    },
                    s(r, "pv_name").into(),
                    crate::render::size(n(r, "pv_size")),
                    crate::render::size(n(r, "pv_used")),
                    crate::render::size(n(r, "pv_free")),
                ]);
            }
            print!("{}", crate::render::indent(&crate::render::table(&t)));
            Ok(0)
        }
        LvmCmd::Vg(VgCmd::Create { vg, devices, force }) => {
            let mut f = Fill::new(c);
            let vg = f.text(vg, "name", "Volume group name", Some("vg0"), None)?;
            let devices = f.pick_many(
                devices,
                "devices",
                "devices for the volume group (md arrays give redundancy)",
                ask::new_devices(&m),
                1,
            )?;
            f.done();
            c.execute_and_show(
                &plan_vg_create(c, &m, &vg, &devices, *force)?,
                Backend::Lvm,
                &vg,
            )
        }
        LvmCmd::Vg(VgCmd::Extend { vg, devices, force }) => {
            let mut f = Fill::new(c);
            let vg = f.pick(vg, "volume group", "volume groups", vg_items(c)?, None)?;
            let devices = f.pick_many(
                devices,
                "devices",
                "devices to add",
                ask::new_devices(&m),
                1,
            )?;
            f.done();
            if !vgs(c)?.iter().any(|r| s(r, "vg_name") == vg) {
                return Err(format!("no volume group {vg}; see bp lvm vg ls"));
            }
            let checked = safety::check_new(&m, c.host, &devices, *force)?;
            let mut p = Plan::new(format!(
                "add {} to volume group {vg}",
                names(&checked.devices)
            ));
            p.warnings = checked.warnings.clone();
            no_redundancy_warning(&m, &checked.devices, &mut p);
            for w in &checked.wipe {
                p.run(&["wipefs", "-a", w]);
            }
            let paths: Vec<&str> = checked.devices.iter().map(|d| d.path.as_str()).collect();
            let mut argv = vec!["pvcreate", "-y"];
            argv.extend(&paths);
            p.run(&argv);
            let mut argv = vec!["vgextend", vg.as_str()];
            argv.extend(&paths);
            p.run(&argv);
            p.destroys = checked
                .devices
                .iter()
                .map(|d| format!("everything on {}", d.kname))
                .collect();
            p.confirm_word = Some(vg.clone());
            c.execute_and_show(&p, Backend::Lvm, &vg)
        }
        LvmCmd::Vg(VgCmd::Reduce { vg, device }) => {
            let mut f = Fill::new(c);
            let vg = f.pick(vg, "volume group", "volume groups", vg_items(c)?, None)?;
            let all = pvs(c)?;
            let mine: Vec<&Row> = all.iter().filter(|r| s(r, "vg_name") == vg).collect();
            let items = ask::rows(
                mine.iter()
                    .map(|r| {
                        vec![
                            s(r, "pv_name").to_string(),
                            format!("{} used", crate::render::size(n(r, "pv_used"))),
                        ]
                    })
                    .collect(),
            );
            let device = f.pick(device, "PV", &format!("PVs of {vg}"), items, None)?;
            f.done();
            let d = safety::resolve(&m, c.host, &device)?;
            let pv = mine
                .iter()
                .find(|r| pv_matches(&m, s(r, "pv_name"), &d.kname))
                .ok_or_else(|| format!("{} is not a PV of {vg}", d.kname))?;
            if mine.len() == 1 {
                return Err(format!(
                    "{} is the last PV of {vg}; remove the whole group with bp lvm vg destroy {vg}",
                    d.kname
                ));
            }
            if n(pv, "pv_used") > 0 {
                return Err(format!(
                    "{} still holds {} of data; move it to the other PVs first: bp lvm pvmove {}",
                    d.kname,
                    crate::render::size(n(pv, "pv_used")),
                    d.kname
                ));
            }
            let path = s(pv, "pv_name").to_string();
            let mut p = Plan::new(format!("take {} out of volume group {vg}", d.kname));
            p.run(&["vgreduce", &vg, &path]);
            p.run(&["pvremove", "-y", &path]);
            p.notes
                .push(format!("{} is free again (bp disk ls)", d.kname));
            c.execute_and_show(&p, Backend::Lvm, &vg)
        }
        LvmCmd::Vg(VgCmd::Destroy { vg, recursive }) => {
            let mut f = Fill::new(c);
            let vg = f.pick(vg, "volume group", "volume groups", vg_items(c)?, None)?;
            f.done();
            c.execute(&plan_vg_destroy(c, &m, &vg, *recursive)?)
        }
        LvmCmd::Lv(LvCmd::Create(a)) => {
            let mut f = Fill::new(c);
            let picked = a.vg.is_none() || a.name.is_none();
            let vg = f.pick(&a.vg, "volume group", "volume groups", vg_items(c)?, None)?;
            let name = f.text(&a.name, "name", "LV name", None, None)?;
            let size = f.text(
                &a.size,
                "size",
                "Size (100G, 100%FREE)",
                Some("100%FREE"),
                Some("--size"),
            )?;
            // Walked through: filesystem and mount come last, as in bp disk format.
            let (fs, mount) = if picked && !a.thin_pool && ask::can_ask(c) {
                let fs = match &a.fs {
                    Some(x) => Some(x.clone()),
                    None => {
                        let v = f.text_raw(
                            "filesystem",
                            "Filesystem: xfs, ext4, btrfs or - for none",
                            Some("xfs"),
                        )?;
                        (v != "-").then(|| {
                            f.add_word("--fs");
                            f.add_word(&v);
                            v
                        })
                    }
                };
                let mount = match (&a.mount, &fs) {
                    (Some(mp), _) => Some(mp.clone()),
                    (None, None) => None,
                    (None, Some(_)) => {
                        let mp = f.text_raw(
                            "mount point",
                            "Mount it at (- for no mount)",
                            Some(&format!("/srv/{name}")),
                        )?;
                        (mp != "-").then(|| {
                            f.add_word("--mount");
                            f.add_word(&mp);
                            mp
                        })
                    }
                };
                (fs, mount)
            } else {
                (a.fs.clone(), a.mount.clone())
            };
            f.done();
            let p = plan_lv_create(c, &m, &vg, &name, &size, a, fs, mount)?;
            c.execute_and_show(&p, Backend::Lvm, &vg)
        }
        LvmCmd::Lv(LvCmd::Resize { lv, size, shrink }) => {
            let mut f = Fill::new(c);
            let lv = f.pick(lv, "LV", "logical volumes", lv_items(c)?, None)?;
            let prompt = resize_prompt(c, &m, &lv);
            let size = f.text(size, "size", &prompt, Some("max"), None)?;
            f.done();
            let (vg, _) = split_lv(&lv)?;
            let vg = vg.to_string();
            c.execute_and_show(
                &plan_lv_resize(c, &m, &lv, &size, *shrink)?,
                Backend::Lvm,
                &vg,
            )
        }
        LvmCmd::Lv(LvCmd::Remove { lv, recursive }) => {
            let mut f = Fill::new(c);
            let lv = f.pick(lv, "LV", "logical volumes", lv_items(c)?, None)?;
            f.done();
            c.execute(&plan_lv_remove(c, &m, &lv, *recursive)?)
        }
        LvmCmd::Pvmove { device, to } => {
            let mut f = Fill::new(c);
            let all = pvs(c)?;
            let items = ask::rows(
                all.iter()
                    .filter(|r| n(r, "pv_used") > 0)
                    .map(|r| {
                        vec![
                            s(r, "pv_name").to_string(),
                            s(r, "vg_name").to_string(),
                            format!("{} used", crate::render::size(n(r, "pv_used"))),
                        ]
                    })
                    .collect(),
            );
            let device = f.pick(device, "PV", "PVs holding data", items, None)?;
            f.done();
            let d = safety::resolve(&m, c.host, &device)?;
            let pv = all
                .iter()
                .find(|r| pv_matches(&m, s(r, "pv_name"), &d.kname))
                .ok_or_else(|| format!("{} is not an LVM PV", d.kname))?;
            let vg = s(pv, "vg_name").to_string();
            if n(pv, "pv_used") == 0 {
                return c.execute(&Plan::unchanged(format!(
                    "move the data off {} (it holds none)",
                    d.kname
                )));
            }
            let room: u64 = all
                .iter()
                .filter(|r| s(r, "vg_name") == vg && !pv_matches(&m, s(r, "pv_name"), &d.kname))
                .map(|r| n(r, "pv_free"))
                .sum();
            if room < n(pv, "pv_used") {
                return Err(format!(
                    "the other PVs of {vg} have {} free, {} holds {}: add a disk first (bp lvm vg extend {vg} DISK)",
                    crate::render::size(room),
                    d.kname,
                    crate::render::size(n(pv, "pv_used"))
                ));
            }
            let path = s(pv, "pv_name").to_string();
            let mut p = Plan::new(format!(
                "move the data off {} in volume group {vg}",
                d.kname
            ));
            let mut argv = vec!["pvmove".to_string(), "-i".into(), "5".into(), path];
            if let Some(t) = to {
                argv.push(safety::resolve(&m, c.host, t)?.path);
            }
            p.push(Step::Live { argv });
            p.notes.push(format!(
                "then take it out: bp lvm vg reduce {vg} {}",
                d.kname
            ));
            c.execute(&p)
        }
    }
}

fn names(ds: &[safety::Device]) -> String {
    ds.iter()
        .map(|d| d.kname.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `pv_name` (as LVM prints it) is the device with kernel name `kname`.
fn pv_matches(m: &Machine, pv_name: &str, kname: &str) -> bool {
    let last = pv_name.rsplit('/').next().unwrap_or(pv_name);
    last == kname || m.block.devs.get(kname).is_some_and(|d| d.name == last)
}

/// Plain disks and partitions (not md, not LUKS on md) carry no redundancy.
fn no_redundancy_warning(m: &Machine, ds: &[safety::Device], p: &mut Plan) {
    let redundant = |k: &str| {
        let mut k = k.to_string();
        loop {
            let Some(d) = m.block.devs.get(&k) else {
                return false;
            };
            if d.typ.starts_with("raid") {
                return true;
            }
            if d.typ != "crypt" {
                return false;
            }
            match d.parents.first() {
                Some(p) => k = p.clone(),
                None => return false,
            }
        }
    };
    let plain: Vec<&str> = ds
        .iter()
        .filter(|d| !redundant(&d.kname))
        .map(|d| d.kname.as_str())
        .collect();
    if !plain.is_empty() {
        p.warn(format!(
            "{} {} no redundancy: if {} fails, the LVs on it are lost. For redundancy put \
             the volume group on an md array (bp mdadm create)",
            plain.join(", "),
            if plain.len() == 1 { "has" } else { "have" },
            if plain.len() == 1 { "it" } else { "one" }
        ));
    }
}

fn plan_vg_create(
    c: &Ctx,
    m: &Machine,
    vg: &str,
    devices: &[String],
    force: bool,
) -> Result<Plan, String> {
    if vg.is_empty() || vg.contains(['/', ' ']) || vg.starts_with('-') {
        return Err(format!("not a usable volume group name: {vg}"));
    }
    if let Some(r) = vgs(c)?.iter().find(|r| s(r, "vg_name") == vg) {
        let have: Vec<String> = pvs(c)?
            .iter()
            .filter(|p| s(p, "vg_name") == vg)
            .map(|p| s(p, "pv_name").to_string())
            .collect();
        let want_same = devices.len() == have.len()
            && devices.iter().all(|d| {
                safety::resolve(m, c.host, d)
                    .is_ok_and(|x| have.iter().any(|h| pv_matches(m, h, &x.kname)))
            });
        if want_same {
            return Ok(Plan::unchanged(format!("create volume group {vg}")));
        }
        return Err(format!(
            "volume group {vg} already exists ({} PVs); to add devices: bp lvm vg extend {vg} DEVICE",
            s(r, "pv_count")
        ));
    }
    let checked = safety::check_new(m, c.host, devices, force)?;
    let mut p = Plan::new(format!(
        "create volume group {vg} on {}",
        names(&checked.devices)
    ));
    p.warnings = checked.warnings.clone();
    no_redundancy_warning(m, &checked.devices, &mut p);
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let paths: Vec<&str> = checked.devices.iter().map(|d| d.path.as_str()).collect();
    let mut argv = vec!["pvcreate", "-y"];
    argv.extend(&paths);
    p.run(&argv);
    let mut argv = vec!["vgcreate", vg];
    argv.extend(&paths);
    p.run(&argv);
    p.destroys = checked
        .devices
        .iter()
        .map(|d| format!("everything on {}", d.kname))
        .collect();
    p.confirm_word = Some(vg.to_string());
    Ok(p)
}

/// Mounts of a device and what is built on it, deepest first, with fs UUIDs.
fn mounts_on(m: &Machine, kname: &str) -> (Vec<String>, Vec<String>) {
    let mut targets = vec![];
    let mut uuids = vec![];
    for k in safety::with_descendants(&m.block, kname) {
        for mt in m
            .block
            .mounts
            .iter()
            .filter(|mt| mt.dev.as_deref() == Some(k.as_str()))
        {
            targets.push(mt.target.clone());
        }
        if let Some(u) = m.block.devs.get(&k).and_then(|d| d.uuid.clone()) {
            uuids.push(u);
        }
    }
    targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
    (targets, uuids)
}

/// Unmount an LV and forget it in fstab; refuse what can't be undone that way.
fn take_down(m: &Machine, lv: &str, kname: &str, p: &mut Plan) -> Result<(), String> {
    let d = m.block.devs.get(kname);
    if d.is_some_and(|d| {
        d.children
            .iter()
            .any(|c| m.block.devs.get(c).is_some_and(|x| x.typ == "crypt"))
    }) {
        return Err(format!(
            "{lv} holds an open LUKS volume; close it first (bp luks close)"
        ));
    }
    let (targets, uuids) = mounts_on(m, kname);
    for t in &targets {
        if safety::system_use(m, kname).is_some() {
            return Err(format!("{lv} is mounted at {t}, which the system needs"));
        }
        p.run(&["umount", t]);
        p.destroys.push(format!(
            "  the mount at {t} (unmounted, its fstab line removed)"
        ));
    }
    for u in uuids {
        p.push(Step::RemoveLines {
            path: "/etc/fstab".into(),
            field: format!("UUID={u}"),
        });
    }
    Ok(())
}

fn plan_vg_destroy(c: &Ctx, m: &Machine, vg: &str, recursive: bool) -> Result<Plan, String> {
    let Some(row) = vgs(c)?.into_iter().find(|r| s(r, "vg_name") == vg) else {
        return Ok(Plan::unchanged(format!(
            "destroy volume group {vg} (no such group)"
        )));
    };
    let mut p = Plan::new(format!("destroy volume group {vg}"));
    p.destroys.push(format!(
        "volume group {vg} ({})",
        crate::render::size(n(&row, "vg_size"))
    ));
    let lvs = lvs(c, Some(vg))?;
    let items: Vec<super::Content> = lvs
        .iter()
        .map(|r| super::Content {
            name: format!("{vg}/{}", s(r, "lv_name")),
            kind: "lv".into(),
            used: Some(n(r, "lv_size")),
        })
        .collect();
    super::guard_contents(c, &mut p, vg, &items, recursive)?;
    for r in &lvs {
        if let Some(k) = lv_kname(m, s(r, "lv_dm_path")) {
            take_down(m, &format!("{vg}/{}", s(r, "lv_name")), &k, &mut p)?;
        }
    }
    if super::systemd_running(c.host) && !lvs.is_empty() {
        p.run(&["systemctl", "daemon-reload"]);
    }
    p.run(&["vgremove", "-f", vg]);
    let pv_paths: Vec<String> = pvs(c)?
        .iter()
        .filter(|r| s(r, "vg_name") == vg)
        .map(|r| s(r, "pv_name").to_string())
        .collect();
    if !pv_paths.is_empty() {
        let mut argv = vec!["pvremove".to_string(), "-y".into()];
        argv.extend(pv_paths);
        p.run(&argv);
    }
    p.confirm_word = Some(vg.to_string());
    Ok(p)
}

#[allow(clippy::too_many_arguments)]
fn plan_lv_create(
    c: &Ctx,
    m: &Machine,
    vg: &str,
    name: &str,
    size: &str,
    a: &LvCreate,
    fs: Option<String>,
    mount: Option<String>,
) -> Result<Plan, String> {
    if name.is_empty() || name.contains(['/', ' ']) || name.starts_with('-') {
        return Err(format!("not a usable LV name: {name}"));
    }
    let vgrow = vgs(c)?
        .into_iter()
        .find(|r| s(r, "vg_name") == vg)
        .ok_or_else(|| format!("no volume group {vg}; see bp lvm vg ls"))?;
    let existing = lvs(c, Some(vg))?;
    if existing.iter().any(|r| s(r, "lv_name") == name) {
        return Ok(Plan::unchanged(format!(
            "create LV {vg}/{name} (it exists)"
        )));
    }
    if let Some(pool) = &a.thin {
        if !existing
            .iter()
            .any(|r| s(r, "lv_name") == pool && s(r, "segtype") == "thin-pool")
        {
            return Err(format!(
                "{vg} has no thin pool {pool}; make one: bp lvm lv create {vg} {pool} --size SIZE --thin-pool"
            ));
        }
    }
    let fs = match (&fs, &mount) {
        (None, Some(_)) => Some("xfs".to_string()),
        _ => fs,
    };
    if let Some(f) = &fs {
        if !format::FILESYSTEMS.contains(&f.as_str()) {
            return Err(format!(
                "unknown filesystem {f}; choose one of: {}",
                format::FILESYSTEMS.join(", ")
            ));
        }
        // mkfs.xfs refuses anything under 300 MB; say so before the LV exists.
        if f == "xfs" && super::zfs::parse_size(size).is_some_and(|b| b < 300_000_000) {
            return Err("xfs needs at least 300 MB; use --size 300M or more, or --fs ext4".into());
        }
    }
    if let Some(mp) = &mount {
        super::check_mountpoint(mp)?;
        if m.block.mounts.iter().any(|mt| mt.target == *mp) {
            return Err(format!("something is already mounted at {mp}"));
        }
    }
    let size_arg = if size.contains('%') {
        vec!["-l".to_string(), size.to_string()]
    } else {
        vec!["-L".to_string(), size.to_string()]
    };
    let what = if a.thin_pool {
        "thin pool"
    } else if a.thin.is_some() {
        "thin LV"
    } else {
        "LV"
    };
    let mut p = Plan::new(format!(
        "create {what} {vg}/{name} ({size}{})",
        mount
            .as_deref()
            .map(|mp| format!(", {} at {mp}", fs.as_deref().unwrap_or("xfs")))
            .unwrap_or_default()
    ));
    let mut argv: Vec<String> = vec!["lvcreate".into(), "-y".into(), "-n".into(), name.into()];
    if a.thin_pool {
        argv.extend(["--type".into(), "thin-pool".into()]);
        argv.extend(size_arg);
        argv.push(vg.into());
    } else if let Some(pool) = &a.thin {
        if size.contains('%') {
            return Err("a thin LV needs a size like 100G (its virtual size)".into());
        }
        argv.extend([
            "-V".into(),
            size.into(),
            "--thin".into(),
            format!("{vg}/{pool}"),
        ]);
    } else {
        argv.extend(size_arg);
        argv.push(vg.into());
    }
    p.run(&argv);
    if a.thin.is_some() {
        p.notes.push(
            "a thin LV can promise more than the pool holds; watch DATA% in bp lvm lv ls".into(),
        );
    }
    if n(&vgrow, "vg_free") == 0 && a.thin.is_none() {
        return Err(format!(
            "{vg} has no free space; add a disk: bp lvm vg extend {vg} DISK"
        ));
    }
    if let Some(f) = fs {
        let uuid = super::new_uuid(c.host)?;
        let dev = format!("/dev/{vg}/{name}");
        format::filesystem_steps(
            &mut p,
            &dev,
            &uuid,
            &Opts {
                fs: f,
                mount,
                label: None,
                no_reserve: false,
            },
        );
    }
    Ok(p)
}

/// What is on an LV: `xfs`, or `luks, xfs` through an open LUKS volume.
fn lv_fs(m: &Machine, kname: &str) -> Option<String> {
    let d = m.block.devs.get(kname)?;
    let fs = d.fstype.clone()?;
    if fs == "crypto_LUKS" {
        let inner = d
            .children
            .first()
            .and_then(|c| m.block.devs.get(c))
            .and_then(|c| c.fstype.clone());
        return Some(match inner {
            Some(i) => format!("luks, {i}"),
            None => "luks (locked)".into(),
        });
    }
    Some(fs)
}

/// The size question names the current size and whether the LV can shrink.
fn resize_prompt(c: &Ctx, m: &Machine, lv: &str) -> String {
    let Ok((vg, name)) = split_lv(lv) else {
        return "New size (100G, max)".into();
    };
    let Some(row) = lvs(c, Some(vg))
        .ok()
        .and_then(|r| r.into_iter().find(|r| s(r, "lv_name") == name))
    else {
        return "New size (100G, max)".into();
    };
    let kname = lv_kname(m, s(&row, "lv_dm_path")).unwrap_or_default();
    let fs = m.block.devs.get(&kname).and_then(|d| d.fstype.clone());
    let now = crate::render::size(n(&row, "lv_size"));
    match fs.as_deref() {
        None | Some("ext2" | "ext3" | "ext4") => {
            format!("New size (now {now}; larger, smaller, or max = all free space)")
        }
        Some("xfs") => format!("New size (XFS can only grow, now {now}; max = all free space)"),
        Some(f) => format!("New size ({f}: bp only grows it, now {now}; max = all free space)"),
    }
}

fn plan_lv_resize(
    c: &Ctx,
    m: &Machine,
    lv: &str,
    size: &str,
    shrink: bool,
) -> Result<Plan, String> {
    let (vg, name) = split_lv(lv)?;
    let row = lvs(c, Some(vg))?
        .into_iter()
        .find(|r| s(r, "lv_name") == name)
        .ok_or_else(|| format!("no LV {lv}; see bp lvm lv ls"))?;
    let cur = n(&row, "lv_size");
    let kname = lv_kname(m, s(&row, "lv_dm_path")).unwrap_or_default();
    let max = size == "max" || size.eq_ignore_ascii_case("100%free");
    if max {
        let free = vgs(c)?
            .iter()
            .find(|r| s(r, "vg_name") == vg)
            .map(|r| n(r, "vg_free"))
            .unwrap_or(0);
        if free == 0 {
            return Ok(Plan::unchanged(format!(
                "grow {lv} to all free space ({vg} has none)"
            )));
        }
        let mut p = Plan::new(format!(
            "grow {lv} by {} (all free space in {vg})",
            crate::render::size(free)
        ));
        p.run(&["lvextend", "-l", "+100%FREE", lv]);
        super::grow_on_top(c, m, &kname, &mut p);
        return Ok(p);
    }
    let want = super::zfs::parse_size(size)
        .ok_or_else(|| format!("not a size: {size} (100G, 2T or max)"))?;
    // LVM rounds to whole extents (4 MiB by default); within that it's the same size.
    if want.abs_diff(cur) < 4 << 20 {
        return Ok(Plan::unchanged(format!("resize {lv} to {size}")));
    }
    if want > cur {
        let mut p = Plan::new(format!(
            "grow {lv} from {} to {size}",
            crate::render::size(cur)
        ));
        p.run(&["lvextend", "-L", size, lv]);
        super::grow_on_top(c, m, &kname, &mut p);
        return Ok(p);
    }
    // Only ext2/3/4 (or an LV with nothing on it) can shrink; say so before
    // mentioning --shrink, so bp never suggests a flag it would then refuse.
    if kname.is_empty() {
        return Err(format!(
            "can't find the block device of {lv}; is it active?"
        ));
    }
    // lsblk can miss a filesystem udev hasn't probed yet; ask blkid before treating
    // the LV as empty, since an empty LV shrinks without a filesystem check.
    let fstype = m
        .block
        .devs
        .get(&kname)
        .and_then(|d| d.fstype.clone())
        .or_else(|| {
            c.read(&[
                "blkid",
                "-p",
                "-o",
                "value",
                "-s",
                "TYPE",
                &format!("/dev/{vg}/{name}"),
            ])
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        });
    match fstype.as_deref() {
        None | Some("ext2" | "ext3" | "ext4") => {}
        Some("xfs") => {
            return Err(format!(
                "{lv} holds XFS, which can only grow ({size} is smaller than {}); \
                 to make it smaller, create a new LV and copy the data",
                crate::render::size(cur)
            ));
        }
        Some("btrfs") => {
            return Err(format!(
                "{lv} holds Btrfs; bp doesn't shrink it (run btrfs filesystem resize, then lvreduce)"
            ));
        }
        Some(other) => {
            return Err(format!(
                "{lv} holds {other}; bp shrinks only ext4 or empty LVs"
            ));
        }
    }
    // A typed-name confirmation is the guard when someone is at the terminal;
    // scripts (no terminal, or --yes) must say --shrink.
    if !shrink && (!ask::can_ask(c) || c.exec.yes) {
        return Err(format!(
            "{size} is smaller than {lv} ({}); shrinking loses what is past the new end: add --shrink",
            crate::render::size(cur)
        ));
    }
    let (targets, _) = mounts_on(m, &kname);
    if !targets.is_empty() && safety::system_use(m, &kname).is_some() {
        return Err(format!(
            "{lv} is mounted at {}, which the system needs; ext4 shrinks only unmounted",
            targets.join(", ")
        ));
    }
    let mut p = Plan::new(format!(
        "shrink {lv} from {} to {size}",
        crate::render::size(cur)
    ));
    // ext4 shrinks only unmounted: unmount, shrink, mount again.
    for t in &targets {
        p.run(&["umount", t]);
    }
    // -r shrinks the filesystem first (e2fsck, resize2fs), then the LV; always passed,
    // so LVM itself also refuses if it finds a filesystem bp didn't.
    p.run(&["lvreduce", "-y", "-r", "-L", size, lv]);
    let dev = format!("/dev/{vg}/{name}");
    for t in &targets {
        p.run(&["mount", &dev, t]);
    }
    if !targets.is_empty() {
        p.warnings.push(format!(
            "{} is unmounted while it shrinks (fsck + resize2fs), then mounted again",
            targets.join(", ")
        ));
    }
    p.destroys.push(format!("whatever {lv} holds past {size}"));
    p.confirm_word = Some(name.to_string());
    Ok(p)
}

fn plan_lv_remove(c: &Ctx, m: &Machine, lv: &str, recursive: bool) -> Result<Plan, String> {
    let (vg, name) = split_lv(lv)?;
    let all = lvs(c, Some(vg))?;
    let Some(row) = all.iter().find(|r| s(r, "lv_name") == name) else {
        return Ok(Plan::unchanged(format!("remove {lv} (no such LV)")));
    };
    let mut p = Plan::new(format!("remove LV {lv}"));
    p.destroys.push(format!(
        "LV {lv} ({})",
        crate::render::size(n(row, "lv_size"))
    ));
    let thin: Vec<&Row> = all.iter().filter(|r| s(r, "pool_lv") == name).collect();
    let items: Vec<super::Content> = thin
        .iter()
        .map(|r| super::Content {
            name: format!("{vg}/{}", s(r, "lv_name")),
            kind: "thin LV".into(),
            used: Some(n(r, "lv_size")),
        })
        .collect();
    super::guard_contents(c, &mut p, lv, &items, recursive)?;
    for r in thin.iter().copied().chain(std::iter::once(row)) {
        if let Some(k) = lv_kname(m, s(r, "lv_dm_path")) {
            take_down(m, &format!("{vg}/{}", s(r, "lv_name")), &k, &mut p)?;
        }
    }
    if super::systemd_running(c.host) {
        p.run(&["systemctl", "daemon-reload"]);
    }
    for r in &thin {
        p.run(&["lvremove", "-y", &format!("{vg}/{}", s(r, "lv_name"))]);
    }
    p.run(&["lvremove", "-y", lv]);
    p.confirm_word = Some(name.to_string());
    Ok(p)
}
