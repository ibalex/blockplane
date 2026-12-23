//! `bp snapshot`: the same commands for ZFS datasets and Btrfs subvolumes.
//!
//! Names are `blockplane-<backend>-<label>-<UTC stamp>`. Retention (`prune`) only ever deletes
//! snapshots bp made, and never the `manual` ones.

use clap::{Args, Subcommand};

use crate::ask::{can_ask, choose};
use serde::Serialize;
use serde_json::json;

use super::{Ctx, print_json};
use crate::model::JSON_VERSION;
use crate::plan::{Plan, Step};
use crate::safety::Machine;
use crate::timeutil;

/// ZFS user property bp sets on its snapshots, so prune can be sure.
const ZFS_PROP: &str = "blockplane:managed";

/// Which backend a snapshot command works on. Always given, never guessed.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq)]
pub enum SnapBackend {
    /// TARGET is a dataset: tank/media
    Zfs,
    /// TARGET is a mounted subvolume's path: /srv/data
    Btrfs,
}

#[derive(Subcommand)]
pub enum SnapshotCmd {
    /// Take a snapshot: `bp snapshot create zfs tank/media`, `bp snapshot create btrfs /srv/data`
    Create {
        /// zfs or btrfs (left out: pick from a list)
        backend: Option<SnapBackend>,
        /// ZFS dataset, or the mount point of a Btrfs subvolume (left out: pick)
        volume: Option<String>,
        /// Label in the name: blockplane-BACKEND-LABEL-TIMESTAMP (default: manual)
        #[arg(long, default_value = "manual")]
        label: String,
        /// ZFS: also every dataset below it
        #[arg(short, long)]
        recursive: bool,
    },
    /// List snapshots: every one (`-a`), one backend's (`bp snapshot ls zfs`), or one
    /// target's (`bp snapshot ls zfs tank/media`). Left out: pick from a list
    Ls {
        backend: Option<SnapBackend>,
        volume: Option<String>,
        /// Every snapshot of every target (with a backend: every one of that backend)
        #[arg(short, long)]
        all: bool,
        /// Btrfs: also how much space each snapshot holds alone (runs `btrfs filesystem
        /// du`, which reads every file: slow on big subvolumes). ZFS always shows it
        #[arg(long)]
        sizes: bool,
    },
    /// List what can be snapshotted, in the form the commands take (`zfs tank/media`)
    Targets,
    /// Roll back to a snapshot: `bp snapshot rollback zfs tank/media@NAME`
    Rollback {
        backend: Option<SnapBackend>,
        /// TARGET@NAME, or just TARGET to pick the snapshot from a list
        snapshot: Option<String>,
        /// ZFS: allow rolling back past newer snapshots (they are destroyed)
        #[arg(long)]
        destroy_newer: bool,
        /// Btrfs: delete the current data instead of saving it first as a snapshot
        /// (blockplane-btrfs-pre-rollback-TIME, which shows in the list)
        #[arg(long)]
        discard_current: bool,
    },
    /// Make a writable clone of a snapshot beside the original, which stays as it is:
    /// `bp snapshot clone zfs tank/media@NAME`. Not mounted or shared unless asked.
    /// Left out, the target and snapshot are picked from lists, then bp asks for
    /// the name, mounting and (ZFS) sharing
    Clone {
        /// zfs or btrfs (left out: pick from a list)
        backend: Option<SnapBackend>,
        /// TARGET@NAME, or just TARGET to pick the snapshot from a list
        snapshot: Option<String>,
        /// Name of the clone. ZFS: a dataset (default DATASET-clone-NAME). Btrfs: a
        /// subvolume at the top level (default SUBVOL-clone-NAME)
        name: Option<String>,
        /// Mount it now (at PATH; ZFS: or where it would inherit)
        #[arg(long, value_name = "PATH", num_args = 0..=1, default_missing_value = "")]
        mount: Option<String>,
        /// ZFS: keep the NFS/SMB sharing it would inherit
        #[arg(long)]
        share: bool,
    },
    /// Delete snapshots: `bp snapshot destroy zfs tank/media@NAME ...`
    Destroy {
        backend: Option<SnapBackend>,
        /// TARGET@NAME ..., or one TARGET to pick the snapshot from a list
        snapshots: Vec<String>,
    },
    /// Delete bp's old snapshots of a volume, keeping the newest per hour/day/
    /// week/month as asked. Manual and non-bp snapshots are never deleted
    Prune(Prune),
}

#[derive(Args, Clone, Default)]
pub struct Keep {
    #[arg(long, default_value_t = 0)]
    pub keep_hourly: usize,
    #[arg(long, default_value_t = 0)]
    pub keep_daily: usize,
    #[arg(long, default_value_t = 0)]
    pub keep_weekly: usize,
    #[arg(long, default_value_t = 0)]
    pub keep_monthly: usize,
}

#[derive(Args)]
pub struct Prune {
    pub backend: Option<SnapBackend>,
    pub volume: Option<String>,
    /// Only snapshots with this label (default: every label but manual)
    #[arg(long)]
    pub label: Option<String>,
    /// ZFS: also every dataset below it
    #[arg(short, long)]
    pub recursive: bool,
    #[command(flatten)]
    pub keep: Keep,
}

/// Where a volume lives.
#[derive(Debug, Clone, PartialEq)]
enum Vol {
    /// A ZFS dataset or zvol.
    Zfs(String),
    /// A mounted Btrfs subvolume: mount point, subvolume path from the top
    /// (`@data`, empty for the top level), filesystem UUID.
    Btrfs {
        mount: String,
        subvol: String,
        uuid: Option<String>,
        snapdir: SnapDir,
    },
}

/// What `<subvolume>/.snapshots` is now. bp makes it a subvolume of its own, so a
/// rollback can move all the snapshots over in one rename.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SnapDir {
    Missing,
    Subvolume,
    /// A plain folder (made by hand): read-only snapshots in it can only move one by
    /// one, made writable for the move.
    Folder,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snap {
    /// `tank/media@blockplane-zfs-daily-20261215T030000Z` or `/srv/data@blockplane-btrfs-...`
    pub id: String,
    pub volume: String,
    pub name: String,
    /// Unix seconds.
    pub created: Option<i64>,
    /// ZFS: space only this snapshot holds.
    pub used: Option<u64>,
    /// Made by bp (`blockplane-` name, and the ZFS property / the .snapshots folder).
    pub managed: bool,
    /// The label part of a bp name.
    pub label: Option<String>,
    /// The live data is based on it: ZFS, the newest; Btrfs, the newest snapshot of
    /// the live subvolume, else the one the live subvolume was made from (a
    /// rollback). None when that one is gone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub base: bool,
}

pub fn run(c: &Ctx, cmd: Option<&SnapshotCmd>) -> Result<u8, String> {
    let m = c.machine();
    let Some(cmd) = cmd else {
        return print_targets(c, &m);
    };
    match cmd {
        SnapshotCmd::Targets => print_targets(c, &m),
        SnapshotCmd::Create {
            backend,
            volume,
            label,
            recursive,
        } => {
            let (b, t, picked) = pick_target(c, &m, *backend, volume.as_deref())?;
            if picked {
                let mut cmd = format!("bp snapshot create {} {t}", b_word(b));
                if label != "manual" {
                    cmd.push_str(&format!(" --label {label}"));
                }
                if *recursive {
                    cmd.push_str(" -r");
                }
                eprintln!("  {cmd}");
            }
            let v = resolve_as(c, &m, b, &t)?;
            c.execute(&plan_create(&v, label, *recursive, timeutil::now())?)
        }
        SnapshotCmd::Ls {
            backend,
            volume,
            all,
            sizes,
        } => {
            if *all && volume.is_some() {
                return Err("-a lists every target's snapshots; leave out the target".into());
            }
            let every = if *all || backend.is_some() {
                None
            } else {
                // The same numbered targets as every other snapshot command, then "all"
                // last, so a target has the same number everywhere.
                let ts = targets(c, &m, None)?;
                let mut items: Vec<String> = ts
                    .iter()
                    .map(|(b, t)| format!("{:<6} {t}", b_word(*b)))
                    .collect();
                items.push("all    every snapshot of every target".to_string());
                let i = choose(c, "target", "snapshot targets (BACKEND TARGET)", &items)?;
                match ts.get(i) {
                    Some((b, t)) => {
                        eprintln!("  bp snapshot ls {} {t}", b_word(*b));
                        Some((*b, t.clone()))
                    }
                    None => {
                        eprintln!("  bp snapshot ls -a");
                        None
                    }
                }
            };
            let mut snaps = match (backend, volume, every) {
                (_, _, Some((b, t))) => list(c, &resolve_as(c, &m, b, &t)?)?,
                (Some(b), Some(v), None) => list(c, &resolve_as(c, &m, *b, v)?)?,
                (backend, _, None) => all_snapshots(c, &m, *backend)?,
            };
            if *sizes {
                btrfs_sizes(c, &mut snaps);
            }
            if c.json() {
                print_json(json!({"version": JSON_VERSION, "snapshots": snaps}));
            } else if snaps.is_empty() {
                println!("    no snapshots");
            } else {
                let now = timeutil::now();
                let mut t = vec![
                    ["SNAPSHOT", "CREATED", "USED", "BY"]
                        .map(String::from)
                        .to_vec(),
                ];
                for s in &snaps {
                    t.push(vec![
                        s.id.clone(),
                        s.created
                            .map(|x| timeutil::ago(now - x))
                            .unwrap_or_else(|| "-".into()),
                        s.used
                            .map(crate::render::size)
                            .unwrap_or_else(|| "-".into()),
                        if s.managed { "bp" } else { "other" }.into(),
                    ]);
                }
                print!("{}", crate::render::indent(&crate::render::table(&t)));
            }
            Ok(0)
        }
        SnapshotCmd::Rollback {
            backend,
            snapshot,
            destroy_newer,
            discard_current,
        } => {
            let (b, v, name, picked) = pick_snapshot(c, &m, *backend, snapshot.as_deref())?;
            if picked {
                eprintln!(
                    "  bp snapshot rollback {} {}@{name}{}",
                    b_word(b),
                    vol_target(&v),
                    match (*destroy_newer, *discard_current) {
                        (true, _) => " --destroy-newer",
                        (_, true) => " --discard-current",
                        _ => "",
                    }
                );
            }
            let name = name.as_str();
            let snaps = list(c, &v)?;
            c.execute(&plan_rollback(
                &v,
                &snaps,
                name,
                *destroy_newer,
                *discard_current,
                &c.host.read("/etc/fstab").unwrap_or_default(),
                timeutil::now(),
            )?)
        }
        SnapshotCmd::Clone {
            backend,
            snapshot,
            name,
            mount,
            share,
        } => {
            let (b, v, snap, picked) = pick_snapshot(c, &m, *backend, snapshot.as_deref())?;
            let snap = snap.as_str();
            let (mut name, mut mount, mut share) = (name.clone(), mount.clone(), *share);
            let asked = picked && can_ask(c);
            if asked {
                clone_questions(&v, snap, &mut name, &mut mount, &mut share)?;
            }
            if picked {
                eprintln!(
                    "  {}",
                    clone_command(b, &v, snap, name.as_deref(), mount.as_deref(), share)
                );
            }
            let plan = match &v {
                Vol::Zfs(ds) => {
                    let a = crate::ops::zfs::DatasetClone {
                        snapshot: Some(format!("{ds}@{snap}")),
                        dataset: Some(name.clone().unwrap_or_else(|| clone_name(ds, snap))),
                        props: vec![],
                        mount: mount.clone(),
                        share,
                    };
                    crate::ops::zfs::plan_clone(c, &a)?
                }
                Vol::Btrfs { .. } => {
                    if share {
                        return Err("--share is for ZFS; Btrfs has no sharing properties".into());
                    }
                    plan_btrfs_clone(&v, snap, name.as_deref(), mount.as_deref())?
                }
            };
            if asked && !c.exec.dry_run && !c.exec.yes {
                eprint!("{}", plan.render());
                if !ask_yes_default("Clone now?")? {
                    return Err("not confirmed; nothing changed".into());
                }
            }
            c.execute(&plan)
        }
        SnapshotCmd::Destroy { backend, snapshots } => {
            let mut chosen: Vec<(Vol, String)> = vec![];
            if snapshots.len() <= 1 {
                let (b, v, name, picked) =
                    pick_snapshot(c, &m, *backend, snapshots.first().map(String::as_str))?;
                if picked {
                    eprintln!(
                        "  bp snapshot destroy {} {}@{name}",
                        b_word(b),
                        vol_target(&v)
                    );
                }
                chosen.push((v, name));
            } else {
                let b =
                    backend.ok_or("give the backend first: bp snapshot destroy zfs|btrfs ...")?;
                for id in snapshots {
                    let (vol, name) = split_id(id)?;
                    let v = resolve_as(c, &m, b, vol)?;
                    if !list(c, &v)?.iter().any(|s| s.name == name) {
                        return Err(format!("no snapshot {id}; see `bp snapshot ls`"));
                    }
                    chosen.push((v, name.to_string()));
                }
            }
            let mut p = Plan::new(format!("destroy {} snapshot(s)", chosen.len()));
            for (v, name) in &chosen {
                destroy_steps(&mut p, v, name);
                p.destroys.push(format!("snapshot {}@{name}", vol_name(v)));
            }
            p.confirm_word = Some("yes".into());
            c.execute(&p)
        }
        SnapshotCmd::Prune(a) => {
            let (b, t, picked) = pick_target(c, &m, a.backend, a.volume.as_deref())?;
            if picked {
                eprintln!("  bp snapshot prune {} {t} ...", b_word(b));
            }
            let v = resolve_as(c, &m, b, &t)?;
            let vols = match (&v, a.recursive) {
                (Vol::Zfs(ds), true) => c
                    .read(&["zfs", "list", "-H", "-o", "name", "-r", ds])?
                    .lines()
                    .map(|l| Vol::Zfs(l.trim().to_string()))
                    .collect(),
                (Vol::Btrfs { .. }, true) => {
                    return Err(
                        "Btrfs snapshots don't include nested subvolumes; prune each one".into(),
                    );
                }
                _ => vec![v],
            };
            let mut plans = vec![];
            for v in &vols {
                plans.push(plan_prune(v, &list(c, v)?, a.label.as_deref(), &a.keep));
            }
            c.execute(&merge(plans, &t))
        }
    }
}

pub(crate) fn b_word(b: SnapBackend) -> &'static str {
    match b {
        SnapBackend::Zfs => "zfs",
        SnapBackend::Btrfs => "btrfs",
    }
}

/// The TARGET part as typed: the dataset, or the Btrfs mount point.
fn vol_target(v: &Vol) -> String {
    match v {
        Vol::Zfs(d) => d.clone(),
        Vol::Btrfs { mount, .. } => mount.clone(),
    }
}

/// Everything that can be snapshotted: ZFS datasets and zvols, and mounted Btrfs
/// subvolumes (not the `.snapshots` folders themselves).
pub(crate) fn targets(
    c: &Ctx,
    m: &Machine,
    only: Option<SnapBackend>,
) -> Result<Vec<(SnapBackend, String)>, String> {
    let mut out = vec![];
    if only != Some(SnapBackend::Btrfs) && c.host.has("zfs") {
        for l in c
            .read(&["zfs", "list", "-H", "-o", "name", "-t", "filesystem,volume"])?
            .lines()
        {
            if !l.trim().is_empty() {
                out.push((SnapBackend::Zfs, l.trim().to_string()));
            }
        }
    }
    if only != Some(SnapBackend::Zfs) {
        let mut seen: Vec<String> = vec![];
        for mt in m.block.mounts.iter().filter(|mt| mt.fstype == "btrfs") {
            let t = mt.target.clone();
            if t.ends_with("/.snapshots") || t.contains("/.snapshots/") || seen.contains(&t) {
                continue;
            }
            seen.push(t.clone());
            out.push((SnapBackend::Btrfs, t));
        }
    }
    Ok(out)
}

/// For `bp configure`'s Snapshots tab: every target ("zfs"/"btrfs", dataset or mount
/// point) with its snapshots, oldest first. Errors leave a target out.
pub(crate) fn overview(c: &Ctx, m: &Machine) -> Vec<(&'static str, String, Vec<Snap>)> {
    let zfs = if c.host.has("zfs") {
        list_zfs(c, None).unwrap_or_default()
    } else {
        vec![]
    };
    let mut out = vec![];
    for (b, t) in targets(c, m, None).unwrap_or_default() {
        let snaps = match b {
            SnapBackend::Zfs => {
                let mut v: Vec<Snap> = zfs.iter().filter(|s| s.volume == t).cloned().collect();
                mark_newest(&mut v);
                v
            }
            SnapBackend::Btrfs => match resolve_as(c, m, b, &t) {
                Ok(v) => list(c, &v).unwrap_or_default(),
                Err(_) => continue,
            },
        };
        out.push((b_word(b), t, snaps));
    }
    out
}

fn print_targets(c: &Ctx, m: &Machine) -> Result<u8, String> {
    let ts = targets(c, m, None)?;
    if c.json() {
        let v: Vec<_> = ts
            .iter()
            .map(|(b, t)| json!({"backend": b_word(*b), "target": t}))
            .collect();
        print_json(json!({"version": JSON_VERSION, "targets": v}));
    } else if ts.is_empty() {
        println!("    nothing to snapshot: no ZFS datasets or mounted Btrfs subvolumes");
    } else {
        println!("    snapshot targets (bp snapshot create BACKEND TARGET):");
        for (b, t) in &ts {
            println!("      {:<6} {t}", b_word(*b));
        }
    }
    Ok(0)
}

/// Backend and target as given, or picked from the list. The bool says a pick happened.
fn pick_target(
    c: &Ctx,
    m: &Machine,
    backend: Option<SnapBackend>,
    target: Option<&str>,
) -> Result<(SnapBackend, String, bool), String> {
    if let (Some(b), Some(t)) = (backend, target) {
        return Ok((b, t.to_string(), false));
    }
    let ts = targets(c, m, backend)?;
    let items: Vec<String> = ts
        .iter()
        .map(|(b, t)| format!("{:<6} {t}", b_word(*b)))
        .collect();
    let i = choose(c, "target", "snapshot targets (BACKEND TARGET)", &items)?;
    let (b, t) = ts[i].clone();
    Ok((b, t, true))
}

/// A snapshot as given (`TARGET@NAME`), or its target and then the snapshot picked
/// from lists (newest first).
fn pick_snapshot(
    c: &Ctx,
    m: &Machine,
    backend: Option<SnapBackend>,
    arg: Option<&str>,
) -> Result<(SnapBackend, Vol, String, bool), String> {
    let (target, name) = match arg.map(|a| a.rsplit_once('@')) {
        Some(Some((t, n))) => (Some(t), Some(n)),
        Some(None) => (arg, None),
        None => (None, None),
    };
    let (b, t, mut picked) = pick_target(c, m, backend, target)?;
    let v = resolve_as(c, m, b, &t)?;
    let snaps = list(c, &v)?;
    let name = match name {
        Some(n) => {
            if !snaps.iter().any(|s| s.name == n) {
                return Err(format!(
                    "no snapshot {t}@{n}; see `bp snapshot ls {} {t}`",
                    b_word(b)
                ));
            }
            n.to_string()
        }
        None => {
            let now = timeutil::now();
            let newest: Vec<&Snap> = snaps.iter().rev().collect();
            let items: Vec<String> = newest
                .iter()
                .map(|s| {
                    format!(
                        "{}  {}  {}",
                        s.name,
                        s.created
                            .map(|x| timeutil::ago(now - x))
                            .unwrap_or_else(|| "-".into()),
                        if s.managed { "bp" } else { "other" }
                    )
                })
                .collect();
            let i = choose(
                c,
                "snapshot",
                &format!("snapshots of {t}, newest first"),
                &items,
            )?;
            picked = true;
            newest[i].name.clone()
        }
    };
    Ok((b, v, name, picked))
}

/// The default clone name for a target and snapshot, as plan_clone/plan_btrfs_clone
/// would choose it.
fn default_clone_name(v: &Vol, snap: &str) -> String {
    match v {
        Vol::Zfs(ds) => clone_name(ds, snap),
        Vol::Btrfs { subvol, .. } => {
            clone_name(if subvol.is_empty() { "top" } else { subvol }, snap)
        }
    }
}

/// Ask one line on the terminal; Enter gives "".
fn ask(prompt: &str) -> Result<String, String> {
    eprint!("{prompt}");
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(line.trim().to_string())
}

/// Yes unless the answer is n/no.
fn ask_yes_default(prompt: &str) -> Result<bool, String> {
    let a = ask(&format!("{prompt} [Y/n]: "))?.to_lowercase();
    Ok(a != "n" && a != "no")
}

fn ask_yes(prompt: &str) -> Result<bool, String> {
    let a = ask(&format!("{prompt} [y/N]: "))?.to_lowercase();
    Ok(a == "y" || a == "yes")
}

/// The clone wizard's questions after the snapshot was picked: name, mount, sharing.
/// Only asks what wasn't given as a flag.
fn clone_questions(
    v: &Vol,
    snap: &str,
    name: &mut Option<String>,
    mount: &mut Option<String>,
    share: &mut bool,
) -> Result<(), String> {
    let zfs = matches!(v, Vol::Zfs(_));
    if name.is_none() {
        let def = default_clone_name(v, snap);
        let what = if zfs {
            "dataset"
        } else {
            "subvolume at the top level"
        };
        let a = ask(&format!("Name of the clone ({what}) [{def}]: "))?;
        if !a.is_empty() {
            *name = Some(a);
        }
    }
    if mount.is_none() && ask_yes("Mount it now?")? {
        let a = if zfs {
            ask("Mount at (Enter: where it would inherit): ")?
        } else {
            let mut a = String::new();
            while a.is_empty() {
                a = ask("Mount at (a path, e.g. /srv/old): ")?;
            }
            a
        };
        *mount = Some(a);
    }
    if zfs && !*share {
        *share = ask_yes("Keep the NFS/SMB sharing it would inherit?")?;
    }
    Ok(())
}

/// The command line that does the same as the wizard's answers.
fn clone_command(
    b: SnapBackend,
    v: &Vol,
    snap: &str,
    name: Option<&str>,
    mount: Option<&str>,
    share: bool,
) -> String {
    let mut cmd = format!("bp snapshot clone {} {}@{snap}", b_word(b), vol_target(v));
    if let Some(n) = name {
        cmd.push_str(&format!(" {n}"));
    }
    match mount {
        Some("") => cmd.push_str(" --mount"),
        Some(p) => cmd.push_str(&format!(" --mount {p}")),
        None => {}
    }
    if share {
        cmd.push_str(" --share");
    }
    cmd
}

/// `tank/media@name` -> (`tank/media`, `name`).
fn split_id(id: &str) -> Result<(&str, &str), String> {
    id.rsplit_once('@')
        .filter(|(v, n)| !v.is_empty() && !n.is_empty())
        .ok_or_else(|| format!("snapshots are written VOLUME@NAME (see `bp snapshot ls`): {id}"))
}

/// Resolve a target for the backend the user named: ZFS takes a dataset name, Btrfs
/// a mounted subvolume's path. No guessing between them.
fn resolve_as(c: &Ctx, m: &Machine, b: SnapBackend, target: &str) -> Result<Vol, String> {
    match b {
        SnapBackend::Zfs if target.starts_with('/') => Err(format!(
            "for zfs give the dataset name (tank/media), not a path: {target}"
        )),
        SnapBackend::Btrfs if !target.starts_with('/') => Err(format!(
            "for btrfs give the subvolume's mount point (/srv/data): {target}"
        )),
        _ => {
            let v = resolve(c, m, target)?;
            match (b, &v) {
                (SnapBackend::Zfs, Vol::Zfs(_)) | (SnapBackend::Btrfs, Vol::Btrfs { .. }) => Ok(v),
                _ => Err(format!("{target} is not a Btrfs subvolume")),
            }
        }
    }
}

fn resolve(c: &Ctx, m: &Machine, volume: &str) -> Result<Vol, String> {
    if volume.starts_with('/') {
        let path = volume.trim_end_matches('/');
        let path = if path.is_empty() { "/" } else { path };
        let mt = m
            .block
            .mounts
            .iter()
            .rev()
            .find(|mt| mt.target == path)
            .ok_or_else(|| format!("{path} is not a mount point; snapshots need a mounted Btrfs subvolume or a ZFS dataset"))?;
        return match mt.fstype.as_str() {
            "btrfs" => {
                let dev = mt.dev.clone().unwrap_or_default();
                let uuid = m
                    .block
                    .devs
                    .get(&dev)
                    .and_then(|d| d.uuid.clone())
                    .or_else(|| {
                        c.host.list("/sys/fs/btrfs").into_iter().find(|u| {
                            c.host
                                .list(&format!("/sys/fs/btrfs/{u}/devices"))
                                .contains(&dev)
                        })
                    });
                let dir = format!("{path}/.snapshots");
                let snapdir = if !c.host.list(path).iter().any(|f| f == ".snapshots") {
                    SnapDir::Missing
                } else if c
                    .host
                    .run_root(&["btrfs", "subvolume", "show", &dir])
                    .is_some_and(|o| o.ok)
                {
                    SnapDir::Subvolume
                } else {
                    SnapDir::Folder
                };
                Ok(Vol::Btrfs {
                    snapdir,
                    mount: path.to_string(),
                    subvol: mt
                        .option("subvol")
                        .unwrap_or("/")
                        .trim_matches('/')
                        .to_string(),
                    uuid,
                })
            }
            "zfs" => Ok(Vol::Zfs(mt.source.clone())),
            fs => Err(format!(
                "{path} is {fs}, which has no snapshots (only ZFS and Btrfs do)"
            )),
        };
    }
    c.require("zfs")?;
    let ok = c
        .host
        .run(&["zfs", "list", "-H", "-o", "name", volume])
        .is_some_and(|o| o.ok);
    if ok {
        Ok(Vol::Zfs(volume.to_string()))
    } else {
        Err(format!(
            "no ZFS dataset {volume}; for Btrfs give the subvolume's mount point (/srv/data)"
        ))
    }
}

fn vol_name(v: &Vol) -> String {
    match v {
        Vol::Zfs(d) => d.clone(),
        Vol::Btrfs { mount, .. } => mount.clone(),
    }
}

fn valid_label(l: &str) -> Result<(), String> {
    if !l.is_empty()
        && l.len() <= 32
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Ok(())
    } else {
        Err(format!(
            "label may use letters, digits, - and _ (up to 32): {l}"
        ))
    }
}

/// `blockplane-zfs-daily-20261215T030000Z` -> (label, time), for that backend's word.
fn parse_name(name: &str, backend: &str) -> Option<(String, i64)> {
    let rest = name
        .strip_prefix("blockplane-")?
        .strip_prefix(backend)?
        .strip_prefix('-')?;
    let (label, stamp) = rest.rsplit_once('-')?;
    Some((label.to_string(), timeutil::parse_stamp(stamp)?))
}

/// The backend word in bp's snapshot names.
fn backend_word(v: &Vol) -> &'static str {
    match v {
        Vol::Zfs(_) => "zfs",
        Vol::Btrfs { .. } => "btrfs",
    }
}

fn plan_create(v: &Vol, label: &str, recursive: bool, now: i64) -> Result<Plan, String> {
    valid_label(label)?;
    let name = format!(
        "blockplane-{}-{label}-{}",
        backend_word(v),
        timeutil::stamp(now)
    );
    let mut p = Plan::new(format!("snapshot {}@{name}", vol_name(v)));
    match v {
        Vol::Zfs(ds) => {
            let mut argv = vec!["zfs".to_string(), "snapshot".into()];
            if recursive {
                argv.push("-r".into());
            }
            argv.extend(["-o".into(), format!("{ZFS_PROP}=on")]);
            argv.push(format!("{ds}@{name}"));
            p.run(&argv);
        }
        Vol::Btrfs { mount, snapdir, .. } => {
            if recursive {
                return Err(
                    "Btrfs snapshots don't include nested subvolumes; snapshot each one".into(),
                );
            }
            let dir = format!("{mount}/.snapshots");
            if *snapdir == SnapDir::Missing {
                p.run(&["btrfs", "subvolume", "create", &dir]);
            }
            p.run(&[
                "btrfs",
                "subvolume",
                "snapshot",
                "-r",
                mount,
                &format!("{dir}/{name}"),
            ]);
        }
    }
    Ok(p)
}

/// Every snapshot of every target (of one backend when given).
pub(crate) fn all_snapshots(
    c: &Ctx,
    m: &Machine,
    backend: Option<SnapBackend>,
) -> Result<Vec<Snap>, String> {
    let want = |b: SnapBackend| backend.is_none_or(|x| x == b);
    let mut all = if want(SnapBackend::Zfs) && c.host.has("zfs") {
        list_zfs(c, None)?
    } else {
        vec![]
    };
    let mut seen: Vec<&str> = vec![];
    for mt in m
        .block
        .mounts
        .iter()
        .filter(|mt| want(SnapBackend::Btrfs) && mt.fstype == "btrfs")
    {
        if !seen.contains(&mt.target.as_str()) {
            seen.push(&mt.target);
            all.extend(list(c, &resolve(c, m, &mt.target)?)?);
        }
    }
    Ok(all)
}

/// ZFS: the live data always grows from the newest snapshot.
fn mark_newest(snaps: &mut [Snap]) {
    let newest = snaps
        .iter()
        .enumerate()
        .max_by_key(|(i, s)| (s.created, *i))
        .map(|(i, _)| i);
    if let Some(i) = newest {
        snaps[i].base = true;
    }
}

/// Btrfs: which snapshot the live subvolume is based on, from `btrfs subvolume list
/// -a -q -u` (paths from the top level): the newest snapshot taken of it (its parent
/// is the live one), else the snapshot it was itself made from (after a rollback).
fn btrfs_base(list: &str, subvol: &str, snaps: &[Snap]) -> Option<String> {
    let mut rows = std::collections::HashMap::new();
    for l in list.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        let after = |k: &str| {
            f.iter()
                .position(|x| *x == k)
                .and_then(|i| f.get(i + 1))
                .copied()
        };
        let path = f
            .iter()
            .position(|x| *x == "path")
            .map(|i| f[i + 1..].join(" "));
        if let (Some(u), Some(p)) = (after("uuid"), path) {
            // -a writes `<FS_TREE>/@data/...` for most rows.
            let p = p.trim_start_matches("<FS_TREE>").trim_start_matches('/');
            rows.insert(p.to_string(), (u, after("parent_uuid")));
        }
    }
    let sub = subvol.trim_matches('/');
    let (live, from) = rows.get(sub)?;
    let of = |name: &str| rows.get(&format!("{sub}/.snapshots/{name}"));
    snaps
        .iter()
        .rev()
        .find(|s| of(&s.name).is_some_and(|(_, p)| p == &Some(*live)))
        .or_else(|| {
            snaps
                .iter()
                .find(|s| of(&s.name).is_some_and(|(u, _)| Some(*u) == *from))
        })
        .map(|s| s.name.clone())
}

fn list(c: &Ctx, v: &Vol) -> Result<Vec<Snap>, String> {
    match v {
        Vol::Zfs(ds) => {
            let mut v = list_zfs(c, Some(ds))?;
            mark_newest(&mut v);
            Ok(v)
        }
        Vol::Btrfs { mount, subvol, .. } => {
            let dir = format!("{mount}/.snapshots");
            let mut out: Vec<Snap> = c
                .host
                .list(&dir)
                .into_iter()
                .map(|name| {
                    let parsed = parse_name(&name, "btrfs");
                    Snap {
                        id: format!("{mount}@{name}"),
                        volume: mount.clone(),
                        created: parsed
                            .as_ref()
                            .map(|(_, t)| *t)
                            .or_else(|| c.host.mtime(&format!("{dir}/{name}"))),
                        used: None,
                        managed: parsed.is_some(),
                        label: parsed.map(|(l, _)| l),
                        base: false,
                        name,
                    }
                })
                .collect();
            out.sort_by_key(|s| s.created);
            if !out.is_empty() {
                let text = c
                    .host
                    .run_root(&["btrfs", "subvolume", "list", "-a", "-q", "-u", mount])
                    .filter(|o| o.ok)
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                if let Some(b) = btrfs_base(&text, subvol, &out) {
                    out.iter_mut()
                        .filter(|s| s.name == b)
                        .for_each(|s| s.base = true);
                }
            }
            Ok(out)
        }
    }
}

/// Btrfs snapshots' exclusive space (what destroying one alone would free), from
/// `btrfs filesystem du -s --raw`. Snapshots it can't measure keep `used: None`.
pub(crate) fn btrfs_sizes(c: &Ctx, snaps: &mut [Snap]) {
    let paths: Vec<String> = snaps
        .iter()
        .filter(|s| s.used.is_none() && s.volume.starts_with('/'))
        .map(|s| format!("{}/.snapshots/{}", s.volume.trim_end_matches('/'), s.name))
        .collect();
    if paths.is_empty() {
        return;
    }
    let mut argv = vec!["btrfs", "filesystem", "du", "-s", "--raw"];
    argv.extend(paths.iter().map(String::as_str));
    let Some(o) = c.host.run_root(&argv) else {
        return;
    };
    let sizes = parse_du(&o.stdout);
    for s in snaps.iter_mut() {
        let p = format!("{}/.snapshots/{}", s.volume.trim_end_matches('/'), s.name);
        if let Some(x) = sizes.get(&p) {
            s.used = Some(*x);
        }
    }
}

/// `btrfs filesystem du -s --raw` lines: Total, Exclusive, Set shared, Filename.
fn parse_du(text: &str) -> std::collections::HashMap<String, u64> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let excl = f.get(1)?.parse().ok()?;
            let path = f.get(3..)?.join(" ");
            Some((path, excl))
        })
        .collect()
}

/// ZFS: space held by each dataset's snapshots together (`usedbysnapshots`), which is
/// more than the sum of their own `used` when several share blocks.
pub(crate) fn zfs_snapshot_totals(c: &Ctx) -> std::collections::HashMap<String, u64> {
    if !c.host.has("zfs") {
        return Default::default();
    }
    c.read(&[
        "zfs",
        "list",
        "-Hp",
        "-t",
        "filesystem,volume",
        "-o",
        "name,usedbysnapshots",
    ])
    .unwrap_or_default()
    .lines()
    .filter_map(|l| {
        let (n, v) = l.split_once('\t')?;
        Some((n.to_string(), v.trim().parse().ok()?))
    })
    .collect()
}

fn list_zfs(c: &Ctx, ds: Option<&str>) -> Result<Vec<Snap>, String> {
    let props = format!("name,creation,used,{ZFS_PROP}");
    let mut argv = vec![
        "zfs", "list", "-Hp", "-t", "snapshot", "-s", "creation", "-o", &props,
    ];
    if let Some(d) = ds {
        argv.extend(["-d", "1", d]);
    }
    let out = c.read(&argv)?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let (vol, name) = f.first()?.split_once('@')?;
            let parsed = parse_name(name, "zfs");
            Some(Snap {
                id: f[0].to_string(),
                volume: vol.to_string(),
                name: name.to_string(),
                created: f.get(1).and_then(|x| x.parse().ok()),
                used: f.get(2).and_then(|x| x.parse().ok()),
                managed: parsed.is_some() && f.get(3) == Some(&"on"),
                label: parsed.map(|(l, _)| l),
                base: false,
            })
        })
        .collect())
}

fn destroy_steps(p: &mut Plan, v: &Vol, name: &str) {
    match v {
        Vol::Zfs(ds) => {
            p.run(&["zfs", "destroy", &format!("{ds}@{name}")]);
        }
        Vol::Btrfs { mount, .. } => {
            p.run(&[
                "btrfs",
                "subvolume",
                "delete",
                &format!("{mount}/.snapshots/{name}"),
            ]);
        }
    }
}

fn plan_rollback(
    v: &Vol,
    snaps: &[Snap],
    name: &str,
    destroy_newer: bool,
    discard_current: bool,
    fstab: &str,
    now: i64,
) -> Result<Plan, String> {
    let vol = vol_name(v);
    let i = snaps
        .iter()
        .position(|s| s.name == name)
        .ok_or_else(|| format!("no snapshot {vol}@{name}; see `bp snapshot ls`"))?;
    let mut p = Plan::new(format!("roll {vol} back to {name}"));
    p.destroys.push(format!("changes to {vol} since {name}"));
    p.confirm_word = Some(vol.clone());
    match v {
        Vol::Zfs(ds) => {
            let newer: Vec<&str> = snaps[i + 1..].iter().map(|s| s.name.as_str()).collect();
            if !newer.is_empty() && !destroy_newer {
                let list: Vec<String> = newer.iter().map(|n| format!("  {ds}@{n}")).collect();
                return Err(format!(
                    "rolling {ds} back to {name} destroys these newer snapshots, and every change since the newest one:\n{}\n\
                     This can't be undone. Back up first, or keep the old state beside it instead:\n  \
                     bp snapshot clone zfs {ds}@{name}   (writable copy beside {ds}, keeps everything)\n\
                     Otherwise run again with --destroy-newer.",
                    list.join("\n"),
                ));
            }
            if !newer.is_empty() {
                p.warn(format!(
                    "{} newer snapshot(s) are destroyed with it; this can't be undone",
                    newer.len()
                ));
            }
            for n in &newer {
                p.destroys.push(format!("newer snapshot {ds}@{n}"));
            }
            let id = format!("{ds}@{name}");
            if newer.is_empty() {
                p.run(&["zfs", "rollback", &id]);
            } else {
                p.run(&["zfs", "rollback", "-r", &id]);
            }
        }
        Vol::Btrfs {
            mount,
            subvol,
            uuid,
            snapdir,
        } => {
            // No in-place rollback: unmount, move the subvolume aside, put a
            // writable snapshot of the chosen one in its place, move the
            // .snapshots folder over (snapshots don't hold nested subvolumes),
            // and mount it again.
            if subvol.is_empty() {
                return Err("can't roll back a Btrfs top level; mount and use a subvolume".into());
            }
            let uuid = uuid.clone().ok_or("can't find the filesystem UUID")?;
            let line = fstab.lines().find(|l| {
                !l.trim_start().starts_with('#')
                    && l.split_whitespace().nth(1) == Some(mount.as_str())
            });
            if line.is_some_and(|l| l.contains("subvolid=")) {
                return Err(format!(
                    "/etc/fstab mounts {mount} by subvolid=, which would still mount the old subvolume after a rollback; use subvol=/{subvol} there"
                ));
            }
            let top = format!("/run/blockplane/btrfs-{uuid}");
            let aside = format!("{subvol}.pre-rollback-{}", timeutil::stamp(now));
            // The current data: saved first as an ordinary read-only snapshot (it
            // shows in the list, can be rolled back to, and prune treats it like any
            // other bp snapshot), or, asked, deleted. Either way the
            // old subvolume goes only once the new one is mounted.
            if discard_current {
                p.destroys.clear();
                p.destroys
                    .push(format!("the current data of {vol} (not saved)"));
            } else {
                let saved = format!("blockplane-btrfs-pre-rollback-{}", timeutil::stamp(now));
                let dir = format!("{mount}/.snapshots");
                if *snapdir == SnapDir::Missing {
                    p.run(&["btrfs", "subvolume", "create", &dir]);
                }
                p.run(&[
                    "btrfs",
                    "subvolume",
                    "snapshot",
                    "-r",
                    mount,
                    &format!("{dir}/{saved}"),
                ]);
                p.destroys.clear();
                p.confirm_word = None;
                p.notes.push(format!(
                    "the current data is kept as snapshot {vol}@{saved}"
                ));
            }
            p.run(&["umount", mount]);
            p.push(Step::Mkdir { path: top.clone() });
            p.run(&["mount", "-o", "subvolid=5", &format!("UUID={uuid}"), &top]);
            p.run(&["mv", &format!("{top}/{subvol}"), &format!("{top}/{aside}")]);
            p.run(&[
                "btrfs",
                "subvolume",
                "snapshot",
                &format!("{top}/{aside}/.snapshots/{name}"),
                &format!("{top}/{subvol}"),
            ]);
            // The copy holds only empty stand-ins for nested subvolumes; the
            // snapshots themselves move over from the old state.
            let from = format!("{top}/{aside}/.snapshots");
            let dir = format!("{top}/{subvol}/.snapshots");
            if *snapdir == SnapDir::Subvolume {
                p.run(&["rmdir", &dir]);
                p.run(&["mv", "-T", &from, &dir]);
            } else {
                // A plain folder can't move between subvolumes, and a read-only
                // snapshot can't be renamed: make each writable for its move.
                p.run(&[
                    "find",
                    &dir,
                    "-mindepth",
                    "1",
                    "-maxdepth",
                    "1",
                    "-type",
                    "d",
                    "-empty",
                    "-delete",
                ]);
                for s in snaps {
                    let (old, new) = (format!("{from}/{}", s.name), format!("{dir}/{}", s.name));
                    p.run(&["btrfs", "property", "set", "-f", "-ts", &old, "ro", "false"]);
                    p.run(&["mv", "-T", &old, &new]);
                    p.run(&["btrfs", "property", "set", "-ts", &new, "ro", "true"]);
                }
            }
            if line.is_some() {
                p.run(&["mount", mount]);
            } else {
                p.run(&[
                    "mount",
                    "-o",
                    &format!("subvol=/{subvol}"),
                    &format!("UUID={uuid}"),
                    mount,
                ]);
            }
            p.run(&["btrfs", "subvolume", "delete", &format!("{top}/{aside}")]);
            p.run(&["umount", &top]);
            p.run(&["rmdir", &top]);
        }
    }
    Ok(p)
}

/// Default clone name: `tank/media` + `blockplane-zfs-manual-2026...` -> `tank/media-clone-manual-2026...`.
fn clone_name(base: &str, snap: &str) -> String {
    format!(
        "{}-clone-{}",
        base.trim_end_matches('/'),
        [
            "blockplane-zfs-",
            "blockplane-btrfs-",
            "bp-zfs-",
            "bp-btrfs-",
            "bp-"
        ]
        .iter()
        .find_map(|p| snap.strip_prefix(p))
        .unwrap_or(snap)
    )
}

/// Btrfs clone: a writable snapshot of the snapshot, as a subvolume at the top level
/// beside the original (made through a temporary top-level mount, as in rollback).
fn plan_btrfs_clone(
    v: &Vol,
    snap: &str,
    name: Option<&str>,
    mount_at: Option<&str>,
) -> Result<Plan, String> {
    let Vol::Btrfs {
        mount,
        subvol,
        uuid,
        ..
    } = v
    else {
        return Err("not a Btrfs subvolume".into());
    };
    let uuid = uuid.clone().ok_or("can't find the filesystem UUID")?;
    let base = if subvol.is_empty() {
        "top"
    } else {
        subvol.as_str()
    };
    let new = name
        .map(String::from)
        .unwrap_or_else(|| clone_name(base, snap));
    if new.is_empty() || new.contains('/') || new.starts_with('.') {
        return Err(format!(
            "a Btrfs clone name is one subvolume name at the top level, not a path: {new}"
        ));
    }
    let top = format!("/run/blockplane/btrfs-{uuid}");
    let src = if subvol.is_empty() {
        format!("{top}/.snapshots/{snap}")
    } else {
        format!("{top}/{subvol}/.snapshots/{snap}")
    };
    let mut p = Plan::new(format!("clone {mount}@{snap} as subvolume {new}"));
    p.push(Step::Mkdir { path: top.clone() });
    p.run(&["mount", "-o", "subvolid=5", &format!("UUID={uuid}"), &top]);
    p.run(&["test", "!", "-e", &format!("{top}/{new}")]);
    p.run(&[
        "btrfs",
        "subvolume",
        "snapshot",
        &src,
        &format!("{top}/{new}"),
    ]);
    p.run(&["umount", &top]);
    p.run(&["rmdir", &top]);
    match mount_at {
        Some(path) if !path.is_empty() => {
            p.push(Step::Mkdir { path: path.into() });
            p.run(&[
                "mount",
                "-o",
                &format!("subvol=/{new}"),
                &format!("UUID={uuid}"),
                path,
            ]);
            p.warn(
                "mounted until reboot (not in /etc/fstab); delete it later with `bp btrfs subvolume delete`",
            );
        }
        Some(_) => return Err("Btrfs: --mount needs a path (--mount /srv/old)".into()),
        None => {
            p.warn(format!(
                "not mounted: mount it with `mount -o subvol=/{new} UUID={uuid} PATH`, or clone with --mount PATH"
            ));
        }
    }
    Ok(p)
}

/// Maps a creation time to its retention bucket (hour, day, week or month number).
type Bucket = fn(i64) -> i64;

/// Which snapshots retention keeps: the newest in each of the newest N hours, days,
/// ISO weeks and months (as sanoid and snapper count). `snaps` must be bp's.
fn keep_set(snaps: &[&Snap], k: &Keep) -> Vec<String> {
    let mut sorted: Vec<&&Snap> = snaps.iter().filter(|s| s.created.is_some()).collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.created));
    let mut keep: Vec<String> = vec![];
    let buckets: [(usize, Bucket); 4] = [
        (k.keep_hourly, |t| t.div_euclid(3600)),
        (k.keep_daily, |t| t.div_euclid(86400)),
        // ISO weeks start on Monday; 1970-01-01 was a Thursday.
        (k.keep_weekly, |t| (t.div_euclid(86400) + 3).div_euclid(7)),
        (k.keep_monthly, |t| {
            let (y, m, ..) = timeutil::civil(t);
            y * 12 + m as i64
        }),
    ];
    for (n, bucket) in buckets {
        let mut seen: Vec<i64> = vec![];
        for s in &sorted {
            if seen.len() >= n {
                break;
            }
            let b = bucket(s.created.unwrap());
            if !seen.contains(&b) {
                seen.push(b);
                if !keep.contains(&s.name) {
                    keep.push(s.name.clone());
                }
            }
        }
    }
    keep
}

fn plan_prune(v: &Vol, snaps: &[Snap], label: Option<&str>, k: &Keep) -> Plan {
    let vol = vol_name(v);
    let ours: Vec<&Snap> = snaps
        .iter()
        .filter(|s| s.managed)
        .filter(|s| match (label, s.label.as_deref()) {
            (Some(l), Some(sl)) => l == sl,
            // Taken by hand, or saved before a rollback: kept unless named.
            (None, Some(sl)) => sl != "manual" && sl != "pre-rollback",
            _ => false,
        })
        .collect();
    let keep = keep_set(&ours, k);
    let drop: Vec<&&Snap> = ours.iter().filter(|s| !keep.contains(&s.name)).collect();
    let action = format!(
        "prune snapshots of {vol}: keep {}, delete {}",
        keep.len(),
        drop.len()
    );
    if drop.is_empty() {
        return Plan::unchanged(action);
    }
    if k.keep_hourly + k.keep_daily + k.keep_weekly + k.keep_monthly == 0 {
        let mut p = Plan::unchanged(action);
        p.warn("no --keep-* given: nothing is deleted");
        return p;
    }
    let mut p = Plan::new(action);
    for s in drop {
        destroy_steps(&mut p, v, &s.name);
    }
    p
}

/// One plan from the prune plans of several datasets.
fn merge(plans: Vec<Plan>, vol: &str) -> Plan {
    if plans.len() == 1 {
        return plans.into_iter().next().unwrap();
    }
    let deletes: usize = plans.iter().map(|p| p.steps.len()).sum();
    let action = format!("prune snapshots of {vol} and below: delete {deletes}");
    let mut out = if deletes == 0 {
        Plan::unchanged(action)
    } else {
        Plan::new(action)
    };
    for p in plans {
        out.steps.extend(p.steps);
        for w in p.warnings {
            if !out.warnings.contains(&w) {
                out.warnings.push(w);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_du_lines() {
        let out = "     Total   Exclusive  Set shared  Filename\n  1048576      4096      1044480  /backup/.snapshots/bp-btrfs-hourly 1\n";
        let m = parse_du(out);
        assert_eq!(m.get("/backup/.snapshots/bp-btrfs-hourly 1"), Some(&4096));
        assert_eq!(m.len(), 1);
    }

    #[test]
    fn btrfs_base_of_live_data() {
        let snaps: Vec<Snap> = ["a", "b", "c"]
            .iter()
            .enumerate()
            .map(|(i, n)| Snap {
                id: format!("/srv/data@{n}"),
                volume: "/srv/data".into(),
                name: n.to_string(),
                created: Some(i as i64),
                used: None,
                managed: false,
                label: None,
                base: false,
            })
            .collect();
        let row = |id: u32, parent: &str, uuid: &str, path: &str| {
            format!("ID {id} gen 9 top level 5 parent_uuid {parent} uuid {uuid} path {path}\n")
        };
        // Taken of the live subvolume in turn: the newest is the base.
        let plain = [
            row(256, "-", "L1", "@data"),
            row(257, "L1", "A", "@data/.snapshots/a"),
            row(258, "L1", "B", "<FS_TREE>/@data/.snapshots/b"),
            row(259, "L1", "C", "<FS_TREE>/@data/.snapshots/c"),
        ]
        .concat();
        assert_eq!(btrfs_base(&plain, "@data", &snaps).as_deref(), Some("c"));
        // Rolled back to a: the live one was made from a, nothing taken of it since.
        let rolled = [
            row(260, "A", "L2", "@data"),
            row(261, "L1", "L1x", "@data.pre-rollback-1"),
            row(257, "L1", "A", "@data/.snapshots/a"),
            row(258, "L1", "B", "@data/.snapshots/b"),
            row(259, "L1", "C", "@data/.snapshots/c"),
        ]
        .concat();
        assert_eq!(btrfs_base(&rolled, "/@data", &snaps).as_deref(), Some("a"));
        // a deleted after that: no mark rather than a wrong one.
        let gone = rolled.replace("@data/.snapshots/a", "@data/.snapshots/zz");
        assert_eq!(btrfs_base(&gone, "@data", &snaps), None);
        assert_eq!(btrfs_base("", "@data", &snaps), None);
    }

    fn snap(name: &str, managed: bool) -> Snap {
        let parsed = parse_name(name, "zfs");
        Snap {
            id: format!("tank/a@{name}"),
            volume: "tank/a".into(),
            name: name.into(),
            created: parsed.as_ref().map(|(_, t)| *t),
            used: None,
            managed: managed && parsed.is_some(),
            label: parsed.map(|(l, _)| l),
            base: false,
        }
    }

    #[test]
    fn names() {
        assert_eq!(
            parse_name("blockplane-zfs-snap-media-20261215T030000Z", "zfs"),
            Some((
                "snap-media".into(),
                timeutil::parse_stamp("20261215T030000Z").unwrap()
            ))
        );
        assert_eq!(parse_name("autosnap_2026", "zfs"), None);
        assert_eq!(
            parse_name("blockplane-zfs-snap-media-20261215T030000Z", "btrfs"),
            None,
            "another backend's name is not ours"
        );
        assert_eq!(parse_name("bp-snap-media-20261215T030000Z", "zfs"), None);
        assert_eq!(
            parse_name("bp-zfs-snap-media-20261215T030000Z", "zfs"),
            None,
            "old bp- names are not ours"
        );
        assert!(valid_label("daily").is_ok());
        assert!(valid_label("bad label").is_err());
        assert_eq!(split_id("tank/a@x").unwrap(), ("tank/a", "x"));
        assert!(split_id("tank/a").is_err());
    }

    #[test]
    fn create_plans() {
        let t = timeutil::parse_stamp("20261215T030000Z").unwrap();
        let p = plan_create(&Vol::Zfs("tank/media".into()), "daily", true, t).unwrap();
        assert_eq!(
            p.steps[0].describe(),
            "zfs snapshot -r -o blockplane:managed=on tank/media@blockplane-zfs-daily-20261215T030000Z"
        );
        let b = Vol::Btrfs {
            mount: "/srv/data".into(),
            subvol: "@data".into(),
            uuid: Some("u".into()),
            snapdir: SnapDir::Missing,
        };
        let p = plan_create(&b, "manual", false, t).unwrap();
        assert_eq!(
            p.steps[0].describe(),
            "btrfs subvolume create /srv/data/.snapshots"
        );
        assert_eq!(
            p.steps[1].describe(),
            "btrfs subvolume snapshot -r /srv/data /srv/data/.snapshots/blockplane-btrfs-manual-20261215T030000Z"
        );
    }

    #[test]
    fn retention() {
        // Hourly snapshots over three days, plus a manual one and someone else's.
        let mut snaps = vec![];
        for d in 13..16 {
            for h in 0..24 {
                snaps.push(snap(
                    &format!("blockplane-zfs-hourly-202612{d:02}T{h:02}0000Z"),
                    true,
                ));
            }
        }
        snaps.push(snap("blockplane-zfs-manual-20261201T000000Z", true));
        snaps.push(snap("before-upgrade", false));
        let k = Keep {
            keep_hourly: 6,
            keep_daily: 3,
            ..Default::default()
        };
        let p = plan_prune(&Vol::Zfs("tank/a".into()), &snaps, None, &k);
        // Keeps the 6 newest hours of the 15th, plus the last of the 14th and 13th.
        assert_eq!(p.steps.len(), 72 - 8, "{}", p.render());
        let text = p.render();
        assert!(!text.contains("blockplane-zfs-manual") && !text.contains("before-upgrade"));
        assert!(!text.contains("20261215T230000Z") && !text.contains("20261214T230000Z"));
        assert!(text.contains("20261215T170000Z"));
        // No rules: nothing is deleted.
        let none = plan_prune(&Vol::Zfs("tank/a".into()), &snaps, None, &Keep::default());
        assert!(none.steps.is_empty());
    }

    #[test]
    fn clone_names() {
        assert_eq!(
            clone_name("tank/media", "blockplane-zfs-manual-20261215T000000Z"),
            "tank/media-clone-manual-20261215T000000Z"
        );
        assert_eq!(
            clone_name("tank/media", "by-hand"),
            "tank/media-clone-by-hand"
        );
        let b = Vol::Btrfs {
            mount: "/srv/data".into(),
            subvol: "@data".into(),
            uuid: Some("u1".into()),
            snapdir: SnapDir::Subvolume,
        };
        let text = plan_btrfs_clone(&b, "blockplane-btrfs-manual-20261214T000000Z", None, None)
            .unwrap()
            .render();
        assert!(text.contains(
            "$ btrfs subvolume snapshot /run/blockplane/btrfs-u1/@data/.snapshots/blockplane-btrfs-manual-20261214T000000Z /run/blockplane/btrfs-u1/@data-clone-manual-20261214T000000Z"
        ), "{text}");
        assert!(
            !text.contains("$ mount -o subvol="),
            "not mounted by default: {text}"
        );
        let text = plan_btrfs_clone(&b, "s", Some("old"), Some("/srv/old"))
            .unwrap()
            .render();
        assert!(
            text.contains("$ mount -o subvol=/old UUID=u1 /srv/old"),
            "{text}"
        );
        assert!(plan_btrfs_clone(&b, "s", Some("a/b"), None).is_err());
        assert!(plan_btrfs_clone(&b, "s", None, Some("")).is_err());
    }

    #[test]
    fn rollback_rules() {
        let snaps = vec![
            snap("blockplane-zfs-manual-20261214T000000Z", true),
            snap("blockplane-zfs-manual-20261215T000000Z", true),
        ];
        let z = Vol::Zfs("tank/a".into());
        let e = plan_rollback(
            &z,
            &snaps,
            "blockplane-zfs-manual-20261214T000000Z",
            false,
            false,
            "",
            0,
        )
        .unwrap_err();
        assert!(e.contains("--destroy-newer"), "{e}");
        assert!(
            e.contains("tank/a@blockplane-zfs-manual-20261215T000000Z"),
            "lists newer: {e}"
        );
        assert!(e.contains("bp snapshot clone zfs"), "{e}");
        let p = plan_rollback(
            &z,
            &snaps,
            "blockplane-zfs-manual-20261214T000000Z",
            true,
            false,
            "",
            0,
        )
        .unwrap();
        assert!(
            p.render()
                .contains("$ zfs rollback -r tank/a@blockplane-zfs-manual-20261214T000000Z")
        );
        let p = plan_rollback(
            &z,
            &snaps,
            "blockplane-zfs-manual-20261215T000000Z",
            false,
            false,
            "",
            0,
        )
        .unwrap();
        assert!(
            p.render()
                .contains("$ zfs rollback tank/a@blockplane-zfs-manual-20261215T000000Z")
        );
        let b = Vol::Btrfs {
            mount: "/srv/data".into(),
            subvol: "@data".into(),
            uuid: Some("u1".into()),
            snapdir: SnapDir::Subvolume,
        };
        let name = "blockplane-zfs-manual-20261214T000000Z";
        let p = plan_rollback(&b, &snaps, name, false, false, "", 0).unwrap();
        let text = p.render();
        assert!(text.contains("$ umount /srv/data"), "{text}");
        assert!(text.contains(&format!(
            "$ btrfs subvolume snapshot /run/blockplane/btrfs-u1/@data.pre-rollback-19700101T000000Z/.snapshots/{name} /run/blockplane/btrfs-u1/@data"
        )));
        assert!(
            text.contains("$ mount -o subvol=/@data UUID=u1 /srv/data"),
            "{text}"
        );
        // The current data is saved first (no typed name: nothing is lost), and
        // the old subvolume goes only after the new one is mounted.
        let saved = "$ btrfs subvolume snapshot -r /srv/data /srv/data/.snapshots/blockplane-btrfs-pre-rollback-19700101T000000Z";
        assert!(text.find(saved) < text.find("$ umount /srv/data"), "{text}");
        assert!(p.confirm_word.is_none() && p.destroys.is_empty(), "{text}");
        let del =
            "$ btrfs subvolume delete /run/blockplane/btrfs-u1/@data.pre-rollback-19700101T000000Z";
        let at = |x: &str| text.find(x).unwrap_or_else(|| panic!("{x}: {text}"));
        assert!(at("$ mount -o subvol=/@data UUID=u1 /srv/data") < at(del));
        assert!(at(del) < at("$ umount /run/blockplane/btrfs-u1"));
        // --discard-current: nothing saved, the name typed.
        let p = plan_rollback(&b, &snaps, name, false, true, "", 0).unwrap();
        assert!(
            !p.render()
                .contains("pre-rollback-19700101T000000Z\n$ umount /srv/data")
        );
        assert!(
            !p.render().contains("snapshot -r /srv/data"),
            "{}",
            p.render()
        );
        assert_eq!(p.confirm_word.as_deref(), Some("/srv/data"));
        assert!(p.render().contains(del));
        let fstab = "UUID=u1 /srv/data btrfs subvol=/@data 0 0\n";
        let p = plan_rollback(&b, &snaps, name, false, false, fstab, 0).unwrap();
        assert!(
            p.render().ends_with("$ mount /srv/data\n")
                || p.render().contains("$ mount /srv/data\n")
        );
        let byid = "UUID=u1 /srv/data btrfs subvolid=258 0 0\n";
        assert!(plan_rollback(&b, &snaps, name, false, false, byid, 0).is_err());
    }
}
