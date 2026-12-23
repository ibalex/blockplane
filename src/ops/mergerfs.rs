//! `bp mergerfs`: pools of mounted disks, kept in /etc/fstab.
//!
//! A pool is one fstab line (`B1:B2 MOUNT fuse.mergerfs OPTIONS`); bp adds, edits and
//! removes that line and mounts or unmounts the pool. Branch changes on a mounted pool
//! go through mergerfs' control file (`MOUNT/.mergerfs`), so nothing is unmounted.
//! The files live on the branch disks: destroying a pool only unmounts it.

use clap::{Args, Subcommand};
use serde_json::json;

use super::snapraid::{candidates, check_distinct, check_mount, mount_items, norm};
use super::{Ctx, print_json};
use crate::ask::{self, Fill, Item};
use crate::detect::block::unescape;
use crate::model::JSON_VERSION;
use crate::plan::{Plan, Step};
use crate::safety::Machine;

const FSTAB: &str = "/etc/fstab";

/// mergerfs create policies (`category.create`).
const POLICIES: &[&str] = &[
    "mfs", "pfrd", "epmfs", "eplfs", "lfs", "lus", "ff", "rand", "epff", "eprand", "msplfs",
    "msppfrd",
];

#[derive(Subcommand)]
pub enum MergerfsCmd {
    /// Pools, then their branches with free space
    Ls,
    /// Pool mounted disks into one mount, kept in /etc/fstab
    #[command(after_help = "Example:
  bp mergerfs create /mnt/storage /mnt/disk1 /mnt/disk2 /mnt/disk3
Then protect it: bp snapraid init --data /mnt/disk1 /mnt/disk2 /mnt/disk3 --parity /mnt/parity1")]
    Create(Create),
    /// Add or remove branches (disks) of a pool, without unmounting it
    #[command(subcommand)]
    Branch(BranchCmd),
    /// Unmount the pool and remove its fstab line. The branch disks and their files stay
    Destroy {
        /// Pool: its mount point or name (left out: picked)
        pool: Option<String>,
    },
}

#[derive(Args)]
pub struct Create {
    /// Where to mount the pool (left out: asked)
    pub mount: Option<String>,
    /// Mount points of the disks to pool (left out: picked)
    pub branches: Vec<String>,
    /// Where new files go: mfs (most free space), pfrd, epmfs, lfs, ff, ...
    #[arg(short, long, default_value = "mfs")]
    pub policy: String,
    /// Don't create files on a branch with less free space than this (auto: 4G, or
    /// 5% of the smallest branch when that is less, so small disks still take files)
    #[arg(long, default_value = "auto", value_name = "SIZE")]
    pub min_free: String,
    /// Extra mergerfs options, comma-separated (added to bp's)
    #[arg(short, long, value_name = "OPTS")]
    pub options: Option<String>,
}

#[derive(Subcommand)]
pub enum BranchCmd {
    /// Add a disk to a pool: a mounted one, or a bare disk that bp formats and mounts
    /// first (`bp mergerfs branch add /srv/pool sdk`)
    Add {
        /// Pool: its mount point or name (left out: picked)
        pool: Option<String>,
        /// Mount point of the disk, or a bare disk (left out: picked)
        path: Option<String>,
        /// For a bare disk: xfs (default), ext4 (made with -m 0) or btrfs
        #[arg(long, visible_alias = "type")]
        fs: Option<String>,
        /// For a bare disk: where to mount it (default: the next free /mnt/diskN)
        #[arg(long)]
        mount: Option<String>,
    },
    /// Take a disk out of a pool; its files stay on it but leave the pool's view
    Remove {
        pool: Option<String>,
        path: Option<String>,
    },
}

/// One mergerfs line of /etc/fstab, and whether it is mounted.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The source field as written: `/mnt/disk1:/mnt/disk2` or `/mnt/disk*`.
    pub source: String,
    pub target: String,
    pub options: String,
    pub mounted: bool,
}

impl Entry {
    /// The pool's name: from `fsname=mergerfs-NAME` (bp's create sets it), so it
    /// stays when the mount moves; else the last part of the mount path.
    pub fn name(&self) -> &str {
        pool_name(&self.options, &self.target)
    }

    /// The parts of the source as written (globs and `=RW` modes kept).
    fn parts(&self) -> Vec<&str> {
        self.source.split(':').filter(|p| !p.is_empty()).collect()
    }

    fn line(&self) -> String {
        format!(
            "{} {} fuse.mergerfs {} 0 0",
            self.source, self.target, self.options
        )
    }

    fn policy(&self) -> Option<&str> {
        self.options.split(',').find_map(|o| {
            o.strip_prefix("category.create=")
                .or_else(|| o.strip_prefix("func.create="))
        })
    }
}

/// A source part's path: `/mnt/disk1=RW` -> `/mnt/disk1`.
fn part_path(p: &str) -> String {
    norm(p.split('=').next().unwrap_or(p))
}

/// A pool's name from its options' `fsname=` (`mergerfs-` dropped), else its path.
pub fn pool_name<'a>(options: &'a str, target: &'a str) -> &'a str {
    options
        .split(',')
        .find_map(|o| o.strip_prefix("fsname="))
        .map(|f| f.strip_prefix("mergerfs-").unwrap_or(f))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| {
            target
                .trim_end_matches('/')
                .rsplit('/')
                .find(|s| !s.is_empty())
                .unwrap_or("mergerfs")
        })
}

pub fn parse_fstab(text: &str) -> Vec<Entry> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| {
            let f: Vec<String> = l.split_whitespace().map(unescape).collect();
            (f.len() >= 3 && f[2] == "fuse.mergerfs").then(|| Entry {
                source: f[0].clone(),
                target: norm(&f[1]),
                options: f.get(3).cloned().unwrap_or_else(|| "defaults".into()),
                mounted: false,
            })
        })
        .collect()
}

/// Pools from fstab, marked mounted or not; mounted pools that fstab doesn't know
/// are listed too (bp can unmount them but not edit their branches).
fn entries(c: &Ctx, m: &Machine) -> Vec<Entry> {
    let mut out = parse_fstab(&c.host.read(FSTAB).unwrap_or_default());
    for mt in m
        .block
        .mounts
        .iter()
        .filter(|mt| mt.fstype == "fuse.mergerfs")
    {
        let t = norm(&mt.target);
        match out.iter_mut().find(|e| e.target == t) {
            Some(e) => e.mounted = true,
            None => out.push(Entry {
                // The mount's source is the branch list unless fsname= renamed it;
                // then ask mergerfs itself.
                source: if mt.source.split(':').all(|p| p.starts_with('/')) {
                    mt.source.clone()
                } else {
                    live_branches(c, &t).unwrap_or_default()
                },
                target: t,
                options: String::new(),
                mounted: true,
            }),
        }
    }
    out
}

/// Branches as mergerfs reports them (`getfattr`, from attr), `=RW` modes dropped.
fn live_branches(c: &Ctx, target: &str) -> Option<String> {
    let o = c.host.run(&[
        "getfattr",
        "-n",
        "user.mergerfs.branches",
        "--only-values",
        &format!("{target}/.mergerfs"),
    ])?;
    let v = o.stdout.trim();
    (o.ok && !v.is_empty()).then(|| {
        v.split(':')
            .map(|p| p.split('=').next().unwrap_or(p))
            .collect::<Vec<_>>()
            .join(":")
    })
}

/// The branch paths a source names, globs matched against current mounts.
fn branches(m: &Machine, e: &Entry) -> Vec<String> {
    let mut out = vec![];
    for p in e.parts() {
        let path = part_path(p);
        if path.contains('*') || path.contains('?') {
            let mut hits: Vec<String> = m
                .block
                .mounts
                .iter()
                .map(|x| norm(&x.target))
                .filter(|t| crate::detect::glob_match(&path, t))
                .collect();
            hits.sort();
            hits.dedup();
            out.extend(hits);
        } else if path.starts_with('/') {
            out.push(path);
        }
    }
    out
}

fn pool_items(es: &[Entry]) -> Vec<Item> {
    ask::rows(
        es.iter()
            .map(|e| {
                vec![
                    e.target.clone(),
                    e.source.clone(),
                    if e.mounted { "mounted" } else { "not mounted" }.into(),
                ]
            })
            .collect(),
    )
}

fn find<'a>(es: &'a [Entry], pool: &str) -> Result<&'a Entry, String> {
    let p = norm(pool);
    es.iter()
        .find(|e| e.target == p || e.name() == pool)
        .ok_or_else(|| format!("no mergerfs pool {pool} (see bp mergerfs ls)"))
}

/// Paths go into an fstab field and a `:`-separated list.
fn check_path(p: &str) -> Result<(), String> {
    if p.contains(|ch: char| ch.is_whitespace() || ch == ':' || ch == ',') {
        return Err(format!(
            "{p}: bp can't put a path with spaces, ':' or ',' in a mergerfs pool"
        ));
    }
    Ok(())
}

/// mergerfs's own default reserve; too big for small branches (every
/// create on a pool of small VM disks failed with "No space left on device").
const MIN_FREE: u64 = 4 << 30;

/// `--min-free auto`: 4G, or 5% of the smallest branch (at least 1M) when smaller.
fn auto_min_free(smallest: Option<u64>) -> String {
    let v = match smallest {
        Some(s) if s / 20 < MIN_FREE => (s / 20).max(1 << 20),
        _ => MIN_FREE,
    };
    if v % (1 << 30) == 0 {
        format!("{}G", v >> 30)
    } else {
        format!("{}M", (v >> 20).max(1))
    }
}

fn options(a: &Create, name: &str, min_free: &str) -> String {
    let mut o = vec![
        "defaults".to_string(),
        "allow_other".into(),
        "cache.files=off".into(),
        format!("category.create={}", a.policy),
        format!("minfreespace={min_free}"),
        format!("fsname=mergerfs-{name}"),
    ];
    // No `nofail`: mergerfs before 2.40-ish (Ubuntu 24.04 has 2.33) refuses unknown
    // options, and a pool mounts even when branches are missing.
    if let Some(x) = &a.options {
        o.extend(x.split(',').filter(|s| !s.is_empty()).map(String::from));
    }
    o.join(",")
}

pub fn run(c: &Ctx, cmd: &MergerfsCmd) -> Result<u8, String> {
    c.require("mergerfs")?;
    let m = c.machine();
    let es = entries(c, &m);
    match cmd {
        MergerfsCmd::Ls => ls(c, &m, &es),
        MergerfsCmd::Create(a) => {
            let mut f = Fill::new(c);
            let mount = f.text(&a.mount, "mount point", "Mount the pool at", None, None)?;
            let taken: Vec<String> = es.iter().flat_map(|e| branches(&m, e)).collect();
            let br = f.pick_many(
                &a.branches,
                "branches",
                "mounted disks to pool",
                mount_items(&m, c.host, &taken),
                1,
            )?;
            f.done();
            c.execute(&plan_create(c, &m, &es, a, &mount, &br)?)
        }
        MergerfsCmd::Branch(b) => {
            let (pool, path, add, fs, mount) = match b {
                BranchCmd::Add {
                    pool,
                    path,
                    fs,
                    mount,
                } => (pool, path, true, fs, mount),
                BranchCmd::Remove { pool, path } => (pool, path, false, &None, &None),
            };
            let mut f = Fill::new(c);
            let pool = f.pick(pool, "pool", "mergerfs pools", pool_items(&es), None)?;
            let e = find(&es, &pool)?;
            let current = branches(&m, e);
            let items = if add {
                let taken: Vec<String> = es.iter().flat_map(|e| branches(&m, e)).collect();
                let mut items = mount_items(&m, c.host, &taken);
                items.extend(super::format::bare_disk_items(&m));
                items
            } else {
                ask::rows(current.iter().map(|b| vec![b.clone()]).collect())
            };
            let what = if add {
                "mounted disks not in a pool, and bare disks"
            } else {
                "branches"
            };
            let path = f.pick(path, "branch", what, items, None)?;
            f.done();
            if !add {
                return c.execute(&plan_remove(c, e, &current, &path)?);
            }
            let path = match super::format::prepare(c, &m, &path, fs, mount, false)? {
                super::format::Prepared::Mounted(p) => p,
                super::format::Prepared::Stop(code, mp) => {
                    if code == 0 {
                        println!("then: bp mergerfs branch add {pool} {mp}");
                    }
                    return Ok(code);
                }
            };
            let m = c.machine();
            c.execute(&plan_add(c, &m, e, &current, &path)?)
        }
        MergerfsCmd::Destroy { pool } => {
            let mut f = Fill::new(c);
            let pool = f.pick(pool, "pool", "mergerfs pools", pool_items(&es), None)?;
            f.done();
            c.execute(&plan_destroy(c, find(&es, &pool)?))
        }
    }
}

fn ls(c: &Ctx, m: &Machine, es: &[Entry]) -> Result<u8, String> {
    let df = |p: &str| -> Option<(String, String, u64, u64)> {
        let o = c
            .host
            .run(&["df", "-B1", "--output=source,fstype,size,avail", p])
            .filter(|o| o.ok)?;
        let l = o.stdout.lines().nth(1)?.to_string();
        let f: Vec<&str> = l.split_whitespace().collect();
        (f.len() == 4).then(|| {
            (
                f[0].to_string(),
                f[1].to_string(),
                f[2].parse().unwrap_or(0),
                f[3].parse().unwrap_or(0),
            )
        })
    };
    let mounted = |b: &str| m.block.mounts.iter().any(|mt| norm(&mt.target) == b);
    if c.json() {
        let pools: Vec<_> = es
            .iter()
            .map(|e| {
                let br: Vec<_> = branches(m, e)
                    .into_iter()
                    .map(|b| {
                        let d = mounted(&b).then(|| df(&b)).flatten();
                        json!({"path": b, "mounted": mounted(&b),
                               "device": d.as_ref().map(|x| &x.0),
                               "fstype": d.as_ref().map(|x| &x.1),
                               "size": d.as_ref().map(|x| x.2),
                               "free": d.as_ref().map(|x| x.3)})
                    })
                    .collect();
                json!({"name": e.name(), "mount": e.target, "mounted": e.mounted,
                       "source": e.source, "policy": e.policy(), "options": e.options,
                       "in_fstab": !e.options.is_empty(), "branches": br})
            })
            .collect();
        print_json(json!({"version": JSON_VERSION, "pools": pools}));
        return Ok(0);
    }
    if es.is_empty() {
        println!("    no mergerfs pools");
        return Ok(0);
    }
    let size = crate::render::size;
    let mut pools = vec![
        ["MOUNT", "STATE", "POLICY", "BRANCHES", "SIZE", "FREE"]
            .map(String::from)
            .to_vec(),
    ];
    let mut rows = vec![
        ["POOL", "BRANCH", "DEVICE", "FS", "SIZE", "FREE"]
            .map(String::from)
            .to_vec(),
    ];
    for e in es {
        let br = branches(m, e);
        let d = e.mounted.then(|| df(&e.target)).flatten();
        let missing = br.iter().filter(|b| !mounted(b)).count();
        let state = match (e.mounted, missing) {
            (false, _) => "not mounted".to_string(),
            (true, 0) => "ok".into(),
            (true, n) => format!("{n} branch(es) not mounted"),
        };
        pools.push(vec![
            e.target.clone(),
            state,
            e.policy().unwrap_or("-").into(),
            br.len().to_string(),
            d.as_ref().map(|x| size(x.2)).unwrap_or("-".into()),
            d.as_ref().map(|x| size(x.3)).unwrap_or("-".into()),
        ]);
        for b in &br {
            let d = mounted(b).then(|| df(b)).flatten();
            rows.push(vec![
                e.name().to_string(),
                b.clone(),
                d.as_ref()
                    .map(|x| x.0.clone())
                    .unwrap_or("NOT MOUNTED".into()),
                d.as_ref().map(|x| x.1.clone()).unwrap_or("-".into()),
                d.as_ref().map(|x| size(x.2)).unwrap_or("-".into()),
                d.as_ref().map(|x| size(x.3)).unwrap_or("-".into()),
            ]);
        }
    }
    let ind = crate::render::indent;
    print!(
        "POOLS\n{}\n\nBRANCHES\n{}",
        ind(&crate::render::table(&pools)),
        ind(&crate::render::table(&rows))
    );
    Ok(0)
}

fn plan_create(
    c: &Ctx,
    m: &Machine,
    es: &[Entry],
    a: &Create,
    mount: &str,
    br: &[String],
) -> Result<Plan, String> {
    if !mount.starts_with('/') {
        return Err(format!("give an absolute mount point: {mount}"));
    }
    let mount = norm(mount);
    check_path(&mount)?;
    if !POLICIES.contains(&a.policy.as_str()) {
        return Err(format!(
            "unknown create policy {}; one of: {}",
            a.policy,
            POLICIES.join(", ")
        ));
    }
    let mut paths = vec![];
    for b in br {
        check_path(b)?;
        paths.push(check_mount(m, b)?);
    }
    check_distinct(m, &paths)?;
    if paths.contains(&mount) || paths.iter().any(|p| mount.starts_with(&format!("{p}/"))) {
        return Err(format!(
            "{mount} is inside a branch; mount the pool elsewhere"
        ));
    }
    let source = paths.join(":");
    if let Some(e) = es.iter().find(|e| e.target == mount) {
        if branches(m, e) == paths && e.mounted {
            return Ok(Plan::unchanged(format!(
                "create mergerfs pool {mount} (exists with these branches)"
            )));
        }
        return Err(format!(
            "{mount} is already a mergerfs pool ({}); change it with bp mergerfs branch add / remove",
            e.source
        ));
    }
    if m.block.mounts.iter().any(|mt| norm(&mt.target) == mount) {
        return Err(format!("something is already mounted at {mount}"));
    }
    // A branch already in another pool: files would show up in both.
    for e in es {
        if let Some(b) = branches(m, e).into_iter().find(|b| paths.contains(b)) {
            return Err(format!("{b} is already a branch of {}", e.target));
        }
    }
    let other = candidates(m, &[]);
    let fs: Vec<&str> = paths
        .iter()
        .filter_map(|p| other.iter().find(|(t, _)| t == p))
        .map(|(_, d)| d.rsplit(' ').next().unwrap_or(""))
        .collect();
    let name = mount.rsplit('/').next().unwrap_or("pool").to_string();
    // Branch sizes, to fit the free-space reserve to them.
    let sizes: Vec<u64> = paths
        .iter()
        .filter_map(|p| {
            let o = c
                .host
                .run(&["df", "-B1", "--output=size", p])
                .filter(|o| o.ok)?;
            o.stdout.lines().nth(1)?.trim().parse().ok()
        })
        .collect();
    let smallest = sizes.iter().copied().min();
    let min_free = if a.min_free == "auto" {
        auto_min_free(smallest)
    } else {
        a.min_free.clone()
    };
    let reserve = super::zfs::parse_size(&min_free)
        .ok_or_else(|| format!("--min-free {min_free}: give a size like 4G or 500M"))?;
    let e = Entry {
        source,
        target: mount.clone(),
        options: options(a, &name, &min_free),
        mounted: false,
    };
    let mut p = Plan::new(format!(
        "create mergerfs pool {mount} over {} ({} policy)",
        paths.join(", "),
        a.policy
    ));
    if paths.len() == 1 {
        p.warn("a pool of one disk works but adds nothing until you add more branches");
    }
    if sizes.len() == paths.len() && sizes.iter().all(|s| *s <= reserve) {
        p.warn(format!(
            "every branch is smaller than --min-free {min_free}: creating files will fail with \"No space left on device\""
        ));
    }
    if fs.windows(2).any(|w| w[0] != w[1]) {
        p.warn(format!(
            "branches have different filesystems ({})",
            fs.join(", ")
        ));
    }
    p.push(Step::Mkdir {
        path: mount.clone(),
    });
    p.push(Step::AppendLine {
        path: FSTAB.into(),
        line: e.line(),
    });
    if super::systemd_running(c.host) {
        p.run(&["systemctl", "daemon-reload"]);
    }
    p.run(&["mount", &mount]);
    Ok(p)
}

/// Rewrite the pool's fstab line with a new source.
fn rewrite(p: &mut Plan, e: &Entry, source: String) {
    let new = Entry {
        source,
        ..e.clone()
    };
    p.push(Step::RemoveLines {
        path: FSTAB.into(),
        field: e.target.clone(),
    });
    p.push(Step::AppendLine {
        path: FSTAB.into(),
        line: new.line(),
    });
}

fn ctl(e: &Entry) -> String {
    format!("{}/.mergerfs", e.target)
}

fn need_fstab(e: &Entry) -> Result<(), String> {
    if e.options.is_empty() {
        return Err(format!(
            "{} isn't in {FSTAB} (mounted by hand?); bp only changes pools it can keep in fstab",
            e.target
        ));
    }
    Ok(())
}

fn plan_add(
    c: &Ctx,
    m: &Machine,
    e: &Entry,
    current: &[String],
    path: &str,
) -> Result<Plan, String> {
    need_fstab(e)?;
    check_path(path)?;
    let path = check_mount(m, path)?;
    if current.contains(&path) {
        return Ok(Plan::unchanged(format!(
            "add {path} to mergerfs pool {} (already a branch)",
            e.target
        )));
    }
    if path == e.target || path.starts_with(&format!("{}/", e.target)) {
        return Err(format!("{path} is inside the pool itself"));
    }
    let mut all = current.to_vec();
    all.push(path.clone());
    check_distinct(m, &all)?;
    let mut p = Plan::new(format!("add {path} to mergerfs pool {}", e.target));
    rewrite(&mut p, e, format!("{}:{path}", e.source));
    if e.mounted {
        p.run(&[
            "setfattr",
            "-n",
            "user.mergerfs.branches",
            "-v",
            &format!("+>{path}"),
            &ctl(e),
        ]);
    }
    if super::snapraid::protects_any(c, current) {
        p.warn(format!(
            "SnapRAID protects this pool's disks; protect the new one too: bp snapraid disk add {path}"
        ));
    }
    Ok(p)
}

fn plan_remove(c: &Ctx, e: &Entry, current: &[String], path: &str) -> Result<Plan, String> {
    need_fstab(e)?;
    let path = norm(path);
    if !current.contains(&path) {
        return Ok(Plan::unchanged(format!(
            "remove {path} from mergerfs pool {} (not a branch)",
            e.target
        )));
    }
    let parts = e.parts();
    let Some(i) = parts.iter().position(|p| part_path(p) == path) else {
        return Err(format!(
            "{path} comes from a pattern in {FSTAB} ({}); edit that line by hand",
            e.source
        ));
    };
    if current.len() == 1 {
        return Err(format!(
            "{path} is the pool's only branch; use bp mergerfs destroy {} instead",
            e.target
        ));
    }
    let mut rest: Vec<&str> = parts.clone();
    rest.remove(i);
    let mut p = Plan::new(format!("remove {path} from mergerfs pool {}", e.target));
    p.warn(format!(
        "the files on {path} stay there but leave the pool's view of {}",
        e.target
    ));
    rewrite(&mut p, e, rest.join(":"));
    if e.mounted {
        p.run(&[
            "setfattr",
            "-n",
            "user.mergerfs.branches",
            "-v",
            &format!("-{path}"),
            &ctl(e),
        ]);
    }
    if super::snapraid::protects_any(c, std::slice::from_ref(&path)) {
        p.warn(format!(
            "SnapRAID still lists {path}; it keeps protecting it until you change snapraid.conf"
        ));
    }
    Ok(p)
}

fn plan_destroy(c: &Ctx, e: &Entry) -> Plan {
    let mut p = Plan::new(format!("destroy mergerfs pool {}", e.target));
    // Unmounted by `bp volume unmount`: only its commented fstab line is left.
    let parked = c.host.read(FSTAB).unwrap_or_default().lines().any(|l| {
        l.strip_prefix(crate::plan::UNMOUNTED)
            .is_some_and(|r| r.split_whitespace().nth(1).map(norm) == Some(e.target.clone()))
    });
    if !e.mounted && e.options.is_empty() && parked {
        p.push(Step::CommentLines {
            path: FSTAB.into(),
            field: e.target.clone(),
            off: false,
        });
        p.push(Step::RemoveLines {
            path: FSTAB.into(),
            field: e.target.clone(),
        });
        p.destroys.push(format!(
            "mergerfs pool {} (not mounted; its fstab line)",
            e.target
        ));
        p.confirm_word = Some(e.name().to_string());
        return p;
    }
    if !e.mounted && e.options.is_empty() {
        return Plan::unchanged(format!("destroy mergerfs pool {} (gone)", e.target));
    }
    if e.mounted {
        p.run(&["umount", &e.target]);
    }
    if !e.options.is_empty() {
        p.push(Step::RemoveLines {
            path: FSTAB.into(),
            field: e.target.clone(),
        });
        if super::systemd_running(c.host) {
            p.run(&["systemctl", "daemon-reload"]);
        }
    }
    p.notes.push(format!(
        "the files stay on the branches ({}); bp mergerfs create brings the pool back",
        e.source
    ));
    p.destroys.push(format!(
        "mergerfs pool {} at {} (unmounted, its fstab line removed)",
        e.name(),
        e.target
    ));
    p.confirm_word = Some(e.name().to_string());
    if super::snapraid::protects_any(
        c,
        &e.parts().iter().map(|x| part_path(x)).collect::<Vec<_>>(),
    ) {
        p.notes
            .push("SnapRAID keeps protecting the disks (bp snapraid destroy to stop)".into());
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fstab_entries() {
        let es = parse_fstab(
            "UUID=x / ext4 defaults 0 1\n\
             # /a:/b /old fuse.mergerfs defaults 0 0\n\
             /mnt/disk1:/mnt/disk2=RO /mnt/storage/ fuse.mergerfs allow_other,category.create=epmfs 0 0\n",
        );
        assert_eq!(es.len(), 1);
        let e = &es[0];
        assert_eq!(e.target, "/mnt/storage");
        assert_eq!(e.name(), "storage");
        assert_eq!(e.policy(), Some("epmfs"));
        assert_eq!(part_path(e.parts()[1]), "/mnt/disk2");
        assert_eq!(
            e.line(),
            "/mnt/disk1:/mnt/disk2=RO /mnt/storage fuse.mergerfs allow_other,category.create=epmfs 0 0"
        );
    }

    #[test]
    fn create_options() {
        let a = Create {
            mount: None,
            branches: vec![],
            policy: "mfs".into(),
            min_free: "4G".into(),
            options: Some("moveonenospc=true".into()),
        };
        let o = options(&a, "storage", "4G");
        assert!(o.contains("category.create=mfs"), "{o}");
        assert!(o.contains("minfreespace=4G"), "{o}");
        // Small branches get a reserve they can meet.
        assert_eq!(auto_min_free(Some(8 << 30)), "409M");
        assert_eq!(auto_min_free(Some(2000 << 30)), "4G");
        assert_eq!(auto_min_free(None), "4G");
        assert_eq!(auto_min_free(Some(4 << 20)), "1M");
        assert!(o.contains("fsname=mergerfs-storage"), "{o}");
        assert!(
            o.ends_with("fsname=mergerfs-storage,moveonenospc=true"),
            "{o}"
        );
        assert!(check_path("/mnt/a b").is_err());
        assert!(check_path("/mnt/a:b").is_err());
    }
}
