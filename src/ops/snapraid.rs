//! `bp snapraid`: SnapRAID parity over mounted data disks. bp writes `snapraid.conf`,
//! checks the disks (mount points, sizes, ext4 parity limit), and puts a safety check in
//! front of `sync` like snapraid-runner: `snapraid diff` first, and stop when too many
//! files were deleted or changed.

use clap::{Args, Subcommand};
use serde_json::json;

use super::{Ctx, print_json};
use crate::ask::{self, Fill, Item};
use crate::detect::pooled::{SnapraidConf, parse_snapraid};
use crate::model::{Backend, JSON_VERSION};
use crate::plan::{Plan, Step};
use crate::safety::Machine;

/// Where bp writes a new config; an existing one is used where it is.
const CONF: &str = "/etc/snapraid.conf";
const CONF_PATHS: &[&str] = &["/etc/snapraid.conf", "/usr/local/etc/snapraid.conf"];
const CONTENT_DIR: &str = "/var/snapraid";
/// ext4 can't hold a file over 16 TiB, and a parity file grows to the largest data disk.
const EXT4_MAX: u64 = 16 << 40;
/// Parity level names, in order.
const LEVELS: &[&str] = &[
    "parity", "2-parity", "3-parity", "4-parity", "5-parity", "6-parity",
];

#[derive(Subcommand)]
pub enum SnapraidCmd {
    /// SnapRAID arrays (as bp sees them: data disks, parity disks), then their volumes
    Ls,
    /// Write snapraid.conf for mounted data and parity disks
    #[command(after_help = "Example:
  bp snapraid init --data /mnt/disk1 /mnt/disk2 /mnt/disk3 --parity /mnt/parity1
Then: bp snapraid sync (the first one reads every disk; it can take hours)")]
    Init(Init),
    /// Add a mounted disk: a data disk, or with --parity the next parity level
    #[command(subcommand)]
    Disk(DiskCmd),
    /// Update parity, after checking with `snapraid diff` that not too many files were
    /// deleted or changed
    Sync(Sync),
    /// Check part of the array against parity (`snapraid scrub`)
    Scrub {
        /// Percent of the array to check (SnapRAID's default: 8)
        #[arg(short, long)]
        percent: Option<u32>,
        /// Only blocks not checked for this many days (SnapRAID's default: 10)
        #[arg(short, long)]
        older_than: Option<u32>,
    },
    /// Repair from parity. With -e only the blocks a scrub or sync found bad; without
    /// it every file is put back as it was at the last sync
    Fix {
        /// Only the blocks marked bad (safe: nothing else is touched)
        #[arg(short = 'e', long)]
        bad_blocks: bool,
        /// Only this data disk (by its snapraid name, d1...)
        #[arg(short, long)]
        disk: Option<String>,
    },
    /// `snapraid status`: sync age, scrub coverage, errors
    Status,
    /// `snapraid diff`: what changed since the last sync
    Diff,
    /// Remove snapraid.conf, the parity files and the content files. Files on the data
    /// disks stay, but nothing protects them any more
    Destroy,
}

#[derive(Args)]
pub struct Init {
    /// Mount points of the data disks (left out: picked)
    #[arg(long, num_args = 1..)]
    pub data: Vec<String>,
    /// Mount points of the parity disks, one per level, at most 6 (left out: picked)
    #[arg(long, num_args = 1..)]
    pub parity: Vec<String>,
    /// Content files (default: /var/snapraid/snapraid.content and one per data disk)
    #[arg(long, num_args = 1..)]
    pub content: Vec<String>,
    /// Allow a parity disk smaller than the largest data disk
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand)]
pub enum DiskCmd {
    /// Add a disk to the array: a mounted one, or a bare disk that bp formats and
    /// mounts first (`bp snapraid disk add sdk`)
    Add {
        /// Mount point, or a bare disk (left out: picked)
        path: Option<String>,
        /// For a bare disk: xfs (default), ext4 (made with -m 0) or btrfs
        #[arg(long, visible_alias = "type")]
        fs: Option<String>,
        /// For a bare disk: where to mount it (default: the next free /mnt/diskN)
        #[arg(long)]
        mount: Option<String>,
        /// Add it as the next parity level instead of a data disk
        #[arg(long)]
        parity: bool,
        /// Data disk name (default: the next dN)
        #[arg(long)]
        name: Option<String>,
        /// Allow a parity disk smaller than the largest data disk
        #[arg(long)]
        force: bool,
    },
    /// Put a new disk in place of a data or parity disk (dead or being retired): bp
    /// unmounts the old one, formats the new one and mounts it at the same path, then
    /// rebuilds its files (or the parity) from the others with `snapraid fix`
    #[command(
        after_help = "  bp snapraid disk replace d2 sdh            data disk d2 (dead or not) onto sdh
  bp snapraid disk replace /mnt/disk2 sdh    the same, by its mount point
  bp snapraid disk replace parity sdh        the parity disk; its parity is rebuilt
Files changed since the last sync can't be rebuilt. Then: bp snapraid sync"
    )]
    Replace {
        /// The disk to replace: its snapraid name (d1, parity), mount point, or the
        /// old disk (left out: picked)
        old: Option<String>,
        /// The new disk (left out: picked from the free disks)
        new: Option<String>,
        /// Filesystem for the new disk: xfs, ext4 (made with -m 0) or btrfs (default:
        /// what the old one had, else xfs)
        #[arg(long, visible_alias = "type")]
        fs: Option<String>,
    },
}

#[derive(Args)]
pub struct Sync {
    /// Stop if more files than this were deleted since the last sync
    #[arg(long, default_value_t = 50)]
    pub max_deleted: usize,
    /// Stop if more files than this were changed (default: no limit)
    #[arg(long)]
    pub max_changed: Option<usize>,
    /// Sync even past the limits
    #[arg(long)]
    pub force: bool,
}

/// The config in use: its path and text, if there is one.
fn config(c: &Ctx) -> Option<(String, String)> {
    CONF_PATHS
        .iter()
        .find_map(|p| c.host.read(p).map(|t| (p.to_string(), t)))
}

fn need_config(c: &Ctx) -> Result<(String, SnapraidConf), String> {
    let (p, t) = config(c).ok_or("no snapraid.conf; start with bp snapraid init")?;
    Ok((p, parse_snapraid(&t)))
}

/// Whether snapraid.conf protects any of these mount points as a data disk.
pub(crate) fn protects_any(c: &Ctx, paths: &[String]) -> bool {
    config(c).is_some_and(|(_, text)| {
        parse_snapraid(&text)
            .data
            .iter()
            .any(|(_, d)| paths.contains(&norm(d)))
    })
}

pub(crate) fn norm(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.into() }
}

/// Size and filesystem type of the filesystem mounted at `path` (`df`).
fn fs_of(c: &Ctx, path: &str) -> Option<(u64, String)> {
    let out = c
        .host
        .run(&["df", "-B1", "--output=size,fstype", path])
        .filter(|o| o.ok)?
        .stdout;
    let l = out.lines().nth(1)?;
    let mut f = l.split_whitespace();
    Some((f.next()?.parse().ok()?, f.next()?.to_string()))
}

/// Mounted data filesystems that could be data or parity disks: real devices, not the
/// system's own mounts.
pub(crate) fn candidates(m: &Machine, skip: &[String]) -> Vec<(String, String)> {
    let system = ["/", "/boot", "/boot/efi", "/usr", "/var", "/home", "/tmp"];
    let mut out: Vec<(String, String)> = vec![];
    for mt in &m.block.mounts {
        let ok_fs = matches!(mt.fstype.as_str(), "xfs" | "ext4" | "ext3" | "btrfs");
        let t = norm(&mt.target);
        if !ok_fs
            || system.contains(&t.as_str())
            || t.starts_with("/boot/")
            || t.starts_with("/run/")
            || skip.contains(&t)
            || out.iter().any(|(x, _)| *x == t)
        {
            continue;
        }
        let dev = mt.dev.clone().unwrap_or_default();
        out.push((t, format!("{} {}", dev, mt.fstype)));
    }
    out
}

pub(crate) fn mount_items(m: &Machine, host: &dyn crate::host::Host, skip: &[String]) -> Vec<Item> {
    // Disks with a filesystem that isn't mounted yet: shown, with how to mount them.
    ask::not_selectable(
        super::format::unmounted_items(m, host)
            .into_iter()
            .map(|i| {
                let d = i.value.clone();
                format!(
                    "{}  not mounted (mount it with: bp disk mount {d})",
                    i.label.trim()
                )
            })
            .collect(),
    );
    ask::rows(
        candidates(m, skip)
            .into_iter()
            .map(|(t, d)| vec![t, d])
            .collect(),
    )
}

/// The path must be a mount point, so parity and data never land on the system disk
/// by mistake (a missing mount would leave an empty directory there).
pub(crate) fn check_mount(m: &Machine, path: &str) -> Result<String, String> {
    if !path.starts_with('/') {
        return Err(format!("give an absolute mount point: {path}"));
    }
    let p = norm(path);
    if !m.block.mounts.iter().any(|mt| norm(&mt.target) == p) {
        return Err(format!(
            "{p} is not a mount point; mount the disk there first"
        ));
    }
    Ok(p)
}

/// Each disk once, each on its own device.
pub(crate) fn check_distinct(m: &Machine, paths: &[String]) -> Result<(), String> {
    let dev = |p: &str| {
        m.block
            .mounts
            .iter()
            .find(|mt| norm(&mt.target) == p)
            .and_then(|mt| mt.dev.clone())
    };
    for (i, a) in paths.iter().enumerate() {
        for b in &paths[i + 1..] {
            if a == b {
                return Err(format!("{a} is named twice"));
            }
            if dev(a).is_some() && dev(a) == dev(b) {
                return Err(format!("{a} and {b} are the same device"));
            }
        }
    }
    Ok(())
}

/// Parity must hold a file as big as the largest data disk.
fn check_parity(
    c: &Ctx,
    p: &mut Plan,
    parity: &str,
    data: &[String],
    force: bool,
) -> Result<(), String> {
    let Some((size, fstype)) = fs_of(c, parity) else {
        p.warn(format!("can't read the size of {parity}"));
        return Ok(());
    };
    if fstype == "ext4" && size > EXT4_MAX {
        return Err(format!(
            "{parity} is ext4 and larger than 16 TiB; ext4 can't hold a parity file that big. Format it XFS"
        ));
    }
    let biggest = data
        .iter()
        .filter_map(|d| fs_of(c, d).map(|(s, _)| (s, d)))
        .max_by_key(|(s, _)| *s);
    if let Some((s, d)) = biggest {
        if s > size {
            let msg = format!(
                "parity {parity} ({}) is smaller than data disk {d} ({}); the parity file can fill it",
                crate::render::size(size),
                crate::render::size(s)
            );
            if !force {
                return Err(format!("{msg} (--force to use it anyway)"));
            }
            p.warn(msg);
        }
    }
    Ok(())
}

/// A long run: its own output shown as it goes, except in --json mode.
fn long(c: &Ctx, argv: &[&str]) -> Step {
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    if c.json() {
        Step::Run { argv }
    } else {
        Step::Live { argv }
    }
}

/// Every disk snapraid.conf names, as (name, mount dir): data disks, then parity
/// levels (the directory holding the parity file).
fn slots(conf: &SnapraidConf) -> Vec<(String, String)> {
    conf.data
        .iter()
        .map(|(n, d)| (n.clone(), norm(d)))
        .chain(conf.parity.iter().filter_map(|(n, f)| {
            std::path::Path::new(f)
                .parent()
                .map(|p| (n.clone(), norm(&p.to_string_lossy())))
        }))
        .collect()
}

/// Which snapraid disk `given` means: a name (d1, parity), a mount dir, or the disk
/// mounted there (sdc, sdc1).
fn resolve_slot(m: &Machine, conf: &SnapraidConf, given: &str) -> Option<(String, String)> {
    let all = slots(conf);
    if let Some(s) = all.iter().find(|(n, d)| n == given || *d == norm(given)) {
        return Some(s.clone());
    }
    let g = given.trim_start_matches("/dev/");
    all.into_iter().find(|(_, d)| {
        m.block.mounts.iter().any(|mt| {
            norm(&mt.target) == *d
                && mt
                    .dev
                    .as_deref()
                    .or(Some(mt.source.as_str()))
                    .map(|s| s.trim_start_matches("/dev/"))
                    .is_some_and(|s| {
                        s == g
                            || s.strip_prefix(g).is_some_and(|r| {
                                r.trim_start_matches('p')
                                    .chars()
                                    .all(|c| c.is_ascii_digit())
                            })
                    })
        })
    })
}

/// Replace a snapraid disk: unmount the old one (and drop its fstab line), format the
/// new one and mount it at the same path, then `snapraid -d NAME fix` and an audit.
fn plan_replace(
    c: &Ctx,
    m: &Machine,
    conf: &SnapraidConf,
    old: &str,
    new: &str,
    fs: Option<&str>,
) -> Result<Plan, String> {
    let (name, dir) = resolve_slot(m, conf, old).ok_or_else(|| {
        let names: Vec<String> = slots(conf)
            .into_iter()
            .map(|(n, d)| format!("{n} ({d})"))
            .collect();
        format!(
            "snapraid has no disk {old}; its disks: {}",
            names.join(", ")
        )
    })?;
    let mounted = m.block.mounts.iter().find(|mt| norm(&mt.target) == dir);
    let parity = conf.parity.iter().any(|(n, _)| *n == name);
    let fs = fs
        .map(String::from)
        .or_else(|| {
            mounted
                .map(|mt| mt.fstype.clone())
                .filter(|t| super::format::FILESYSTEMS.contains(&t.as_str()))
        })
        .unwrap_or_else(|| "xfs".into());
    let o = super::format::Opts {
        fs: fs.clone(),
        mount: Some(dir.clone()),
        label: None,
        no_reserve: fs == "ext4",
    };
    let fp = super::format::plan_in_place(c, m, new, &o)?;
    let mut p = Plan::new(format!(
        "replace snapraid {} {name} ({dir}) with {new}, then rebuild it from the others",
        if parity { "parity disk" } else { "data disk" }
    ));
    p.warnings = fp.warnings.clone();
    if let Some(mt) = mounted {
        p.warnings.push(format!(
            "{dir} is still mounted from {}: it is unmounted and its fstab line removed; its files are rebuilt on {new} from parity, not copied",
            mt.source
        ));
        p.run(&["umount", &dir]);
    }
    p.push(Step::RemoveLines {
        path: "/etc/fstab".into(),
        field: dir.clone(),
    });
    p.steps.extend(fp.steps);
    p.destroys = fp.destroys;
    p.confirm_word = fp.confirm_word;
    p.push(long(c, &["snapraid", "-d", &name, "fix"]));
    if !parity {
        p.push(long(c, &["snapraid", "-d", &name, "-a", "check"]));
    }
    p.notes.push(format!(
        "files changed on {name} since the last sync can't be rebuilt; when it is done: bp snapraid sync"
    ));
    Ok(p)
}

/// Counts from `snapraid diff`'s summary.
#[derive(Debug, Default, PartialEq)]
pub struct DiffCounts {
    pub added: usize,
    pub removed: usize,
    pub updated: usize,
    pub moved: usize,
    pub copied: usize,
    pub restored: usize,
}

pub fn parse_diff(out: &str) -> Option<DiffCounts> {
    let mut d = DiffCounts::default();
    let mut seen = false;
    for l in out.lines() {
        let mut f = l.split_whitespace();
        let (Some(n), Some(word), None) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let Ok(n) = n.parse::<usize>() else { continue };
        let slot = match word {
            "added" => &mut d.added,
            "removed" => &mut d.removed,
            "updated" => &mut d.updated,
            "moved" => &mut d.moved,
            "copied" => &mut d.copied,
            "restored" => &mut d.restored,
            "equal" => {
                seen = true;
                continue;
            }
            _ => continue,
        };
        *slot = n;
        seen = true;
    }
    seen.then_some(d)
}

/// Data and parity paths that aren't mounted now: a whole disk missing.
fn missing(m: &Machine, conf: &SnapraidConf) -> Vec<String> {
    let mounted = |p: &str| m.block.mounts.iter().any(|mt| norm(&mt.target) == norm(p));
    let mut out = vec![];
    for (n, d) in &conf.data {
        if !mounted(d) {
            out.push(format!("data {n} ({d})"));
        }
    }
    for (_, f) in &conf.parity {
        let dir = std::path::Path::new(f)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !mounted(&dir) {
            out.push(format!("parity {f}"));
        }
    }
    out
}

pub fn run(c: &Ctx, cmd: &SnapraidCmd) -> Result<u8, String> {
    c.require("snapraid")?;
    let m = c.machine();
    match cmd {
        SnapraidCmd::Ls => super::backend_ls(c, Backend::Snapraid, "ARRAYS", "VOLUMES"),
        SnapraidCmd::Init(a) => {
            let mut f = Fill::new(c);
            let data = f.pick_many(
                &a.data,
                "data disks",
                "mounted disks for data (bp snapraid init --data ...)",
                mount_items(&m, c.host, &[]),
                1,
            )?;
            let data: Vec<String> = data.iter().map(|d| norm(d)).collect();
            let parity = if a.parity.is_empty() {
                let items = mount_items(&m, c.host, &data);
                let v = f.pick_many(&[], "parity disks", "mounted disks for parity", items, 1)?;
                v.iter().map(|d| norm(d)).collect()
            } else {
                a.parity.iter().map(|d| norm(d)).collect::<Vec<_>>()
            };
            f.done_with(|args| init_command(args, &data, &parity, a));
            c.execute(&plan_init(c, &m, &data, &parity, a)?)
        }
        SnapraidCmd::Disk(DiskCmd::Replace { old, new, fs }) => {
            let (_, conf) = need_config(c)?;
            let mut f = Fill::new(c);
            let rows = slots(&conf)
                .into_iter()
                .map(|(n, dir)| {
                    let on = m
                        .block
                        .mounts
                        .iter()
                        .find(|mt| norm(&mt.target) == dir)
                        .map(|mt| mt.source.clone())
                        .unwrap_or_else(|| "not mounted".into());
                    vec![n, dir, on]
                })
                .collect();
            let old = f.pick(old, "disk", "snapraid disks", ask::rows(rows), None)?;
            let new = f.pick(
                new,
                "new disk",
                "free disks",
                super::format::bare_disk_items(&m),
                None,
            )?;
            f.done();
            c.execute(&plan_replace(c, &m, &conf, &old, &new, fs.as_deref())?)
        }
        SnapraidCmd::Disk(DiskCmd::Add {
            path,
            fs,
            mount,
            parity,
            name,
            force,
        }) => {
            let (conf_path, conf) = need_config(c)?;
            let used: Vec<String> = conf
                .data
                .iter()
                .map(|(_, d)| norm(d))
                .chain(conf.parity.iter().filter_map(|(_, f)| {
                    std::path::Path::new(f)
                        .parent()
                        .map(|p| norm(&p.to_string_lossy()))
                }))
                .collect();
            let mut f = Fill::new(c);
            let mut items = mount_items(&m, c.host, &used);
            items.extend(super::format::bare_disk_items(&m));
            let path = f.pick(
                path,
                "mount point",
                "mounted disks not in the array, and bare disks",
                items,
                None,
            )?;
            f.done();
            let path = match super::format::prepare(c, &m, &path, fs, mount, *parity)? {
                super::format::Prepared::Mounted(p) => p,
                super::format::Prepared::Stop(code, mp) => {
                    if code == 0 {
                        println!(
                            "then: bp snapraid disk add {mp}{}",
                            if *parity { " --parity" } else { "" }
                        );
                    }
                    return Ok(code);
                }
            };
            let m = c.machine();
            let path = check_mount(&m, &path)?;
            if used.contains(&path) {
                return c.execute(&Plan::unchanged(format!(
                    "add {path} to snapraid (already in it)"
                )));
            }
            let mut all = used.clone();
            all.push(path.clone());
            check_distinct(&m, &all)?;
            let mut p;
            if *parity {
                let level = LEVELS
                    .iter()
                    .find(|l| !conf.parity.iter().any(|(k, _)| k == *l))
                    .ok_or("SnapRAID has 6 parity levels at most")?;
                p = Plan::new(format!("add {path} to snapraid as {level}"));
                let data: Vec<String> = conf.data.iter().map(|(_, d)| norm(d)).collect();
                check_parity(c, &mut p, &path, &data, *force)?;
                p.push(Step::AppendLine {
                    path: conf_path,
                    line: format!("{level} {path}/snapraid.{level}"),
                });
            } else {
                let name = match name {
                    Some(n) => n.clone(),
                    None => (1..)
                        .map(|i| format!("d{i}"))
                        .find(|n| !conf.data.iter().any(|(x, _)| x == n))
                        .unwrap_or_default(),
                };
                if conf.data.iter().any(|(x, _)| *x == name) {
                    return Err(format!("snapraid already has a data disk named {name}"));
                }
                p = Plan::new(format!("add {path} to snapraid as data disk {name}"));
                for (_, pf) in &conf.parity {
                    let dir = std::path::Path::new(pf)
                        .parent()
                        .map(|x| norm(&x.to_string_lossy()))
                        .unwrap_or_default();
                    check_parity(c, &mut p, &dir, std::slice::from_ref(&path), *force)?;
                }
                p.push(Step::AppendLine {
                    path: conf_path,
                    line: format!("data {name} {path}/"),
                });
            }
            p.warn("not protected until the next sync: bp snapraid sync");
            c.execute(&p)
        }
        SnapraidCmd::Sync(s) => {
            let (_, conf) = need_config(c)?;
            let out = c
                .host
                .run_root(&["snapraid", "diff"])
                .ok_or("snapraid is not installed")?;
            let text = format!("{}{}", out.stdout, out.stderr);
            let Some(d) = parse_diff(&text) else {
                return Err(format!(
                    "snapraid diff failed, so bp won't sync: {}",
                    super::first_error(&out.stderr, &out.stdout)
                ));
            };
            let changed = d.updated + d.moved + d.copied + d.restored;
            // Never synced: no content file yet. An empty array shows no changes, but it
            // still needs the first sync to write the content and parity files (else
            // bp check keeps saying "no snapraid sync yet").
            let first =
                !conf.content.is_empty() && conf.content.iter().all(|f| c.host.mtime(f).is_none());
            if d.added + d.removed + changed == 0 && out.ok && !first {
                return c.execute(&Plan::unchanged(
                    "snapraid sync (no changes since the last sync)",
                ));
            }
            let mut p = Plan::new(if first && d.added + d.removed + changed == 0 {
                "snapraid sync (the first one: writes the content and parity files)".to_string()
            } else {
                format!(
                    "snapraid sync ({} added, {} removed, {} updated, {} moved/copied)",
                    d.added,
                    d.removed,
                    d.updated,
                    d.moved + d.copied
                )
            });
            let mut over = vec![];
            if d.removed > s.max_deleted {
                over.push(format!(
                    "{} files deleted (limit {})",
                    d.removed, s.max_deleted
                ));
            }
            if let Some(mc) = s.max_changed {
                if changed > mc {
                    over.push(format!("{changed} files changed (limit {mc})"));
                }
            }
            if !over.is_empty() {
                let msg = format!(
                    "{} since the last sync; a sync now would make them unrecoverable. Check with `bp snapraid diff`, then --force",
                    over.join(", ")
                );
                if !s.force {
                    return Err(msg);
                }
                p.warn(msg);
            }
            // --force also passes SnapRAID's own guard against a data disk that is now
            // empty (often a disk that didn't mount).
            if s.force {
                p.push(long(c, &["snapraid", "--force-empty", "sync"]));
            } else {
                p.push(long(c, &["snapraid", "sync"]));
            }
            c.execute(&p)
        }
        SnapraidCmd::Scrub {
            percent,
            older_than,
        } => {
            need_config(c)?;
            let mut argv = vec!["snapraid".to_string(), "scrub".into()];
            if let Some(n) = percent {
                argv.extend(["-p".into(), n.to_string()]);
            }
            if let Some(n) = older_than {
                argv.extend(["-o".into(), n.to_string()]);
            }
            let mut p = Plan::new("snapraid scrub");
            let v: Vec<&str> = argv.iter().map(String::as_str).collect();
            p.push(long(c, &v));
            c.execute(&p)
        }
        SnapraidCmd::Fix { bad_blocks, disk } => {
            let (_, conf) = need_config(c)?;
            let gone = missing(&m, &conf);
            if *bad_blocks && !gone.is_empty() {
                return Err(format!(
                    "not mounted: {}. A whole disk missing needs a rebuild onto a new disk, not a block fix",
                    gone.join(", ")
                ));
            }
            let disk = match disk {
                Some(d) if !conf.data.iter().any(|(n, _)| n == d) => {
                    return Err(format!("no data disk {d} in snapraid.conf"));
                }
                d => d.clone(),
            };
            let mut argv = vec!["snapraid".to_string()];
            if *bad_blocks {
                argv.push("-e".into());
            }
            if let Some(d) = &disk {
                argv.extend(["-d".into(), d.clone()]);
            }
            argv.push("fix".into());
            let mut p = Plan::new(if *bad_blocks {
                "snapraid fix: the blocks marked bad".to_string()
            } else {
                format!(
                    "snapraid fix: {} back to the last sync",
                    disk.as_deref()
                        .map(|d| format!("data disk {d}"))
                        .unwrap_or_else(|| "every file".into())
                )
            });
            let v: Vec<&str> = argv.iter().map(String::as_str).collect();
            p.push(long(c, &v));
            if !*bad_blocks {
                p.destroys.push(
                    "changes made since the last sync to files that differ from parity (they go back as they were)"
                        .into(),
                );
                p.confirm_word = Some("fix".into());
            }
            c.execute(&p)
        }
        SnapraidCmd::Status | SnapraidCmd::Diff => {
            need_config(c)?;
            let verb = if matches!(cmd, SnapraidCmd::Status) {
                "status"
            } else {
                "diff"
            };
            let out = c
                .host
                .run_root(&["snapraid", verb])
                .ok_or("snapraid is not installed")?;
            if c.json() {
                let mut v = json!({"version": JSON_VERSION, "output": out.stdout});
                if verb == "diff" {
                    if let Some(d) = parse_diff(&out.stdout) {
                        v["diff"] = json!({"added": d.added, "removed": d.removed,
                            "updated": d.updated, "moved": d.moved, "copied": d.copied,
                            "restored": d.restored});
                    }
                }
                print_json(v);
            } else {
                print!("{}", out.stdout);
                eprint!("{}", out.stderr);
            }
            // diff exits 2 when there are differences: that's an answer, not an error.
            Ok(if out.ok || verb == "diff" { 0 } else { 1 })
        }
        SnapraidCmd::Destroy => {
            let Some((path, text)) = config(c) else {
                return c.execute(&Plan::unchanged("destroy snapraid (no snapraid.conf)"));
            };
            let conf = parse_snapraid(&text);
            let mut p = Plan::new("destroy snapraid");
            for (_, f) in &conf.parity {
                p.run(&["rm", "-f", f]);
            }
            for f in &conf.content {
                p.run(&["rm", "-f", f]);
                p.run(&["rm", "-f", &format!("{f}.tmp"), &format!("{f}.lock")]);
            }
            p.run(&["rm", "-f", &path]);
            p.destroys.push(format!(
                "SnapRAID parity ({}) and content files; the data disks keep their files, unprotected",
                conf.parity
                    .iter()
                    .map(|(_, f)| f.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            p.warn("remove snapraid schedules from /etc/blockplane/config.json, then bp schedule apply");
            p.confirm_word = Some("snapraid".into());
            c.execute(&p)
        }
    }
}

fn init_command(_args: &[String], data: &[String], parity: &[String], a: &Init) -> String {
    let mut s = format!(
        "bp snapraid init --data {} --parity {}",
        data.join(" "),
        parity.join(" ")
    );
    if !a.content.is_empty() {
        s.push_str(&format!(" --content {}", a.content.join(" ")));
    }
    if a.force {
        s.push_str(" --force");
    }
    s
}

/// The snapraid.conf bp writes.
pub fn conf_text(data: &[String], parity: &[String], content: &[String]) -> String {
    let mut s = String::from(
        "# Written by `bp snapraid init`. Edit by hand or with `bp snapraid disk add`.\n",
    );
    for (i, p) in parity.iter().enumerate() {
        s.push_str(&format!("{} {p}/snapraid.{}\n", LEVELS[i], LEVELS[i]));
    }
    for c in content {
        s.push_str(&format!("content {c}\n"));
    }
    for (i, d) in data.iter().enumerate() {
        s.push_str(&format!("data d{} {d}/\n", i + 1));
    }
    s.push_str("exclude *.unrecoverable\nexclude /tmp/\nexclude /lost+found/\nexclude .Trash-*/\n");
    s
}

fn plan_init(
    c: &Ctx,
    m: &Machine,
    data: &[String],
    parity: &[String],
    a: &Init,
) -> Result<Plan, String> {
    if parity.len() > LEVELS.len() {
        return Err("SnapRAID has 6 parity levels at most".into());
    }
    let data: Vec<String> = data
        .iter()
        .map(|d| check_mount(m, d))
        .collect::<Result<_, _>>()?;
    let parity: Vec<String> = parity
        .iter()
        .map(|d| check_mount(m, d))
        .collect::<Result<_, _>>()?;
    let all: Vec<String> = data.iter().chain(&parity).cloned().collect();
    check_distinct(m, &all)?;
    let content: Vec<String> = if a.content.is_empty() {
        std::iter::once(format!("{CONTENT_DIR}/snapraid.content"))
            .chain(data.iter().map(|d| format!("{d}/.snapraid.content")))
            .collect()
    } else {
        a.content.clone()
    };
    if content.len() < parity.len() + 1 {
        return Err(format!(
            "SnapRAID needs at least {} content files with {} parity level(s)",
            parity.len() + 1,
            parity.len()
        ));
    }
    let text = conf_text(&data, &parity, &content);
    let action = format!("snapraid: {} data, {} parity", data.len(), parity.len());
    if let Some((path, old)) = config(c) {
        if old == text {
            return Ok(Plan::unchanged(action));
        }
        return Err(format!(
            "{path} exists already; add disks with `bp snapraid disk add`, or start over with `bp snapraid destroy`"
        ));
    }
    let mut p = Plan::new(action);
    for par in &parity {
        check_parity(c, &mut p, par, &data, a.force)?;
    }
    if content.iter().any(|f| f.starts_with(CONTENT_DIR)) {
        p.push(Step::Mkdir {
            path: CONTENT_DIR.into(),
        });
    }
    p.push(Step::WriteFile {
        path: CONF.into(),
        content: text,
    });
    p.warn(
        "nothing is protected until the first sync: bp snapraid sync (it reads every disk; hours)",
    );
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_a_data_disk() {
        let h = crate::host::FixtureHost::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/mixed"
        ));
        let c = Ctx {
            host: &h,
            exec: crate::plan::Exec {
                dry_run: true,
                yes: false,
                json: true,
                no_input: true,
            },
        };
        let m = c.machine();
        let (_, conf) = need_config(&c).unwrap();
        // By name or by mount point: the same disk.
        assert_eq!(
            resolve_slot(&m, &conf, "/mnt/disk2/"),
            Some(("d2".into(), "/mnt/disk2".into()))
        );
        assert_eq!(
            resolve_slot(&m, &conf, "parity"),
            Some(("parity".into(), "/mnt/parity1".into()))
        );
        let p = plan_replace(&c, &m, &conf, "d2", "sdf", None).unwrap();
        let r = p.render();
        assert!(r.contains("umount /mnt/disk2"), "{r}");
        if std::env::var_os("BP_SHOW").is_some() {
            println!("{r}");
        }
        assert!(r.contains("snapraid -d d2 fix"), "{r}");
        assert!(r.contains("snapraid -d d2 -a check"), "{r}");
        assert_eq!(p.confirm_word.as_deref(), Some("sdf"));
        let fstab = r.find("remove lines").unwrap_or(0);
        assert!(
            r.find("mkfs").unwrap() > fstab,
            "old fstab line goes first: {r}"
        );
        assert!(plan_replace(&c, &m, &conf, "d9", "sdf", None).is_err());
    }

    #[test]
    fn diff_summary() {
        let out = "  12345 equal\n       3 added\n      61 removed\n       2 updated\n       0 moved\n       1 copied\n       0 restored\nThere are differences!\n";
        let d = parse_diff(out).unwrap();
        assert_eq!((d.added, d.removed, d.updated, d.copied), (3, 61, 2, 1));
        assert!(parse_diff("No configuration file found\n").is_none());
    }

    #[test]
    fn config_text() {
        let t = conf_text(
            &["/mnt/disk1".into(), "/mnt/disk2".into()],
            &["/mnt/parity1".into(), "/mnt/parity2".into()],
            &[
                "/var/snapraid/snapraid.content".into(),
                "/mnt/disk1/.snapraid.content".into(),
            ],
        );
        let c = parse_snapraid(&t);
        assert_eq!(
            c.data,
            [
                ("d1".to_string(), "/mnt/disk1/".to_string()),
                ("d2".into(), "/mnt/disk2/".into())
            ]
        );
        assert_eq!(
            c.parity[1],
            ("2-parity".into(), "/mnt/parity2/snapraid.2-parity".into())
        );
        assert_eq!(c.content.len(), 2);
    }
}
