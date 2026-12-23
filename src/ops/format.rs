//! `bp disk format`: one GPT partition over the whole disk, a filesystem on it, an
//! fstab line by UUID and a mount. Also the first step when a bare disk is picked as a
//! mergerfs branch or SnapRAID disk, so adding one never needs tools outside bp.

use super::Ctx;
use crate::ask::{self, Fill, Item};
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

pub const FILESYSTEMS: &[&str] = &["xfs", "ext4", "btrfs"];

pub struct Opts {
    /// xfs (default, as RHEL does), ext4 or btrfs.
    pub fs: String,
    pub mount: Option<String>,
    pub label: Option<String>,
    /// ext4 with no blocks reserved for root (`-m 0`): data disks for mergerfs/SnapRAID.
    pub no_reserve: bool,
}

pub fn run(
    c: &Ctx,
    disk: &Option<String>,
    fs: &Option<String>,
    mount: &Option<String>,
    label: &Option<String>,
) -> Result<u8, String> {
    let m = c.machine();
    let mut f = Fill::new(c);
    let picked = disk.is_none();
    let disk = f.pick(disk, "disk", "free disks", ask::free_disks(&m), None)?;
    // Walked through: the filesystem and the mount point come after the disk.
    let (fs, mount) = if picked && ask::can_ask(c) {
        let fs = ask_fs(&mut f, fs)?;
        let mount = match mount {
            Some(mp) => Some(mp.clone()),
            None => {
                let mp = f.text_raw(
                    "mount point",
                    "Mount it at (- for no mount)",
                    Some(&next_mount(c, &m)),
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
        (fs.clone().unwrap_or_else(|| "xfs".into()), mount.clone())
    };
    f.done();
    let o = Opts {
        fs,
        mount,
        label: label.clone(),
        no_reserve: false,
    };
    c.execute(&plan(c, &m, &disk, &o)?)
}

/// The first partition of a disk: `sdb1`, `nvme0n1p1`, `loop3p1`.
pub fn first_partition(kname: &str) -> String {
    if kname.ends_with(|ch: char| ch.is_ascii_digit()) {
        format!("{kname}p1")
    } else {
        format!("{kname}1")
    }
}

pub fn plan(c: &Ctx, m: &Machine, disk: &str, o: &Opts) -> Result<Plan, String> {
    plan_inner(c, m, disk, o, false)
}

/// The same, for a disk taking the place of one mounted at `o.mount` now (bp
/// snapraid disk replace unmounts that one first in the same plan).
pub fn plan_in_place(c: &Ctx, m: &Machine, disk: &str, o: &Opts) -> Result<Plan, String> {
    plan_inner(c, m, disk, o, true)
}

fn plan_inner(c: &Ctx, m: &Machine, disk: &str, o: &Opts, in_place: bool) -> Result<Plan, String> {
    if !FILESYSTEMS.contains(&o.fs.as_str()) {
        return Err(format!(
            "unknown filesystem {}; choose one of: {}",
            o.fs,
            FILESYSTEMS.join(", ")
        ));
    }
    if let Some(mp) = &o.mount {
        super::check_mountpoint(mp)?;
        if !in_place && m.block.mounts.iter().any(|mt| mt.target == *mp) {
            return Err(format!("something is already mounted at {mp}"));
        }
    }
    // Old signatures are fine to erase here: the typed disk name confirms it, as for
    // `bp disk wipe`. Anything in use (mounted, in an array) is still refused.
    let checked = safety::check_new(m, c.host, &[disk.to_string()], true)?;
    let d = &checked.devices[0];
    if d.typ != "disk" && d.typ != "loop" {
        return Err(format!(
            "{} is a {}; bp disk format takes a whole disk",
            d.kname, d.typ
        ));
    }
    // mkfs.xfs refuses anything under 300 MB; say so before the disk is touched.
    if o.fs == "xfs" && d.size > 0 && d.size < (302 << 20) {
        return Err(format!(
            "{} is {}; xfs needs at least 300 MiB after the partition table: use --fs ext4",
            d.kname,
            crate::render::size(d.size)
        ));
    }
    let part = format!("/dev/{}", first_partition(&d.kname));
    let uuid = super::new_uuid(c.host)?;
    let mut p = Plan::new(format!(
        "format {} as {}{}",
        d.kname,
        o.fs,
        o.mount
            .as_deref()
            .map(|mp| format!(", mounted at {mp}"))
            .unwrap_or_default()
    ));
    p.warnings = checked.warnings.clone();
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    // One partition from 1 MiB to the end, type Linux filesystem.
    p.run(&[
        "sh",
        "-c",
        &format!(
            "printf 'label: gpt\\n,,L\\n' | sfdisk --quiet --wipe always {}",
            d.path
        ),
    ]);
    if c.host.has("udevadm") {
        p.run(&["udevadm", "settle"]);
    }
    filesystem_steps(&mut p, &part, &uuid, o);
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(d.kname.clone());
    Ok(p)
}

/// The filesystem as given, or picked from a numbered menu.
pub fn ask_fs(f: &mut Fill, given: &Option<String>) -> Result<String, String> {
    if let Some(g) = given {
        return Ok(g.clone());
    }
    let items: Vec<crate::ask::Item> = FILESYSTEMS
        .iter()
        .map(|fs| crate::ask::Item {
            value: fs.to_string(),
            label: fs_label(fs).to_string(),
        })
        .collect();
    let v = f.pick_raw("filesystem", "Filesystem", &items)?;
    if v != "xfs" {
        f.add_word("--fs");
        f.add_word(&v);
    }
    Ok(v)
}

/// How a filesystem is offered in menus.
pub fn fs_label(fs: &str) -> &str {
    match fs {
        "xfs" => "xfs    the default (as RHEL does); grows, can't shrink",
        "ext4" => "ext4   can shrink while unmounted",
        "btrfs" => "btrfs  checksums and snapshots on one disk",
        o => o,
    }
}

/// mkfs with a UUID bp chose (so the fstab line is known up front), then with a mount
/// point: mkdir, a `nofail` fstab line by that UUID, mount.
pub fn filesystem_steps(p: &mut Plan, dev: &str, uuid: &str, o: &Opts) {
    let mut mkfs: Vec<String> = match o.fs.as_str() {
        "xfs" => vec![
            "mkfs.xfs".into(),
            "-f".into(),
            "-m".into(),
            format!("uuid={uuid}"),
        ],
        "ext4" => {
            let mut v = vec![
                "mkfs.ext4".into(),
                "-q".into(),
                "-F".into(),
                "-U".into(),
                uuid.to_string(),
            ];
            if o.no_reserve {
                v.extend(["-m".into(), "0".into()]);
            }
            v
        }
        _ => vec![
            "mkfs.btrfs".into(),
            "-q".into(),
            "-f".into(),
            "-U".into(),
            uuid.to_string(),
        ],
    };
    if let Some(l) = &o.label {
        mkfs.extend(["-L".into(), l.clone()]);
    }
    mkfs.push(dev.to_string());
    p.run(&mkfs);
    if let Some(mp) = &o.mount {
        let opts = if o.fs == "btrfs" {
            "noatime,nofail 0 0"
        } else {
            "defaults,nofail 0 2"
        };
        p.push(Step::Mkdir { path: mp.clone() });
        p.push(Step::AppendLine {
            path: "/etc/fstab".into(),
            line: format!("UUID={uuid} {mp} {} {opts}", o.fs),
        });
        p.run(&["mount", mp.as_str()]);
    }
}

/// Free disks offered next to mounted disks, for a picker of mergerfs branches and
/// SnapRAID disks.
pub fn bare_disk_items(m: &Machine) -> Vec<Item> {
    ask::free_disks(m)
        .into_iter()
        .map(|i| Item {
            label: format!("{}  (bare: format and mount it first)", i.label),
            value: i.value,
        })
        .collect()
}

pub enum Prepared {
    /// Go on with this mount point.
    Mounted(String),
    /// Stop here with this exit code: a dry run (with the mount point it would have
    /// used), or the format was cancelled.
    Stop(u8, String),
}

/// A mount point as given, or for a disk: format it, mount it at `mount` (or the next
/// free /mnt/diskN) and return that path. The format is its own plan with its own
/// confirmation.
pub fn prepare(
    c: &Ctx,
    m: &Machine,
    given: &str,
    fs: &Option<String>,
    mount: &Option<String>,
    // A SnapRAID parity disk: ext4 can't hold a parity file over 16 TiB.
    parity: bool,
) -> Result<Prepared, String> {
    if given.starts_with('/') && !given.starts_with("/dev/") {
        return Ok(Prepared::Mounted(given.to_string()));
    }
    let mut f = Fill::new(c);
    let interactive = ask::can_ask(c);
    let asked = interactive && (fs.is_none() || mount.is_none());
    let fs = if interactive {
        ask_fs(&mut f, fs)?
    } else {
        fs.clone().unwrap_or_else(|| "xfs".into())
    };
    let mp = match mount {
        Some(mp) => mp.clone(),
        None => {
            let default = next_mount(c, m);
            if interactive {
                f.text_raw("mount point", &format!("Mount {given} at"), Some(&default))?
            } else {
                default
            }
        }
    };
    if parity && fs == "ext4" {
        let d = safety::resolve(m, c.host, given)?;
        if d.size > 16 << 40 {
            return Err(format!(
                "{} is over 16 TiB: an ext4 parity disk can't hold its parity file. Use XFS",
                d.kname
            ));
        }
    }
    if asked {
        eprintln!("  bp disk format {given} --fs {fs} --mount {mp}");
    }
    let o = Opts {
        fs,
        mount: Some(mp.clone()),
        label: None,
        no_reserve: true,
    };
    let code = c.execute(&plan(c, m, given, &o)?)?;
    if code != 0 || c.exec.dry_run {
        return Ok(Prepared::Stop(code, mp));
    }
    Ok(Prepared::Mounted(mp))
}

/// Filesystems `bp disk mount` (and pooling) takes as they are.
const KEEP_FS: &[&str] = &["xfs", "ext4", "ext3", "btrfs"];

/// The one filesystem on a disk: the disk itself, or its only partition with a
/// filesystem; a partition given by name is taken as it is. Returns (kname, fstype, uuid).
pub fn sole_fs(
    m: &Machine,
    host: &dyn crate::host::Host,
    kname: &str,
) -> Result<(String, String, String), String> {
    let b = &m.block;
    let d = b
        .devs
        .get(kname)
        .ok_or_else(|| format!("no device {kname}; see bp disk ls"))?;
    // lsblk, else blkid reading the device (lsblk has neither without udev).
    let probe = |k: &str| -> Option<(String, String)> {
        let x = b.devs.get(k)?;
        if let Some(fs) = &x.fstype {
            return Some((fs.clone(), x.uuid.clone().unwrap_or_default()));
        }
        let out = host
            .run_root(&["blkid", "-p", "-o", "export", &format!("/dev/{k}")])
            .filter(|o| o.ok)?
            .stdout;
        let get = |key: &str| {
            out.lines()
                .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
                .map(String::from)
        };
        Some((get("TYPE")?, get("UUID").unwrap_or_default()))
    };
    let with_fs = |k: &str| probe(k).map(|(fs, uuid)| (k.to_string(), fs, uuid));
    let own = with_fs(kname);
    let found = if own.is_some() {
        own
    } else {
        let parts: Vec<_> = d
            .children
            .iter()
            .filter(|c| b.devs.get(*c).is_some_and(|x| x.is_part()))
            .filter_map(|c| with_fs(c))
            .collect();
        if parts.len() > 1 {
            return Err(format!(
                "{kname} has {} filesystems ({}); name the partition, e.g. bp disk mount {}",
                parts.len(),
                parts
                    .iter()
                    .map(|p| format!("{} {}", p.0, p.1))
                    .collect::<Vec<_>>()
                    .join(", "),
                parts[0].0
            ));
        }
        parts.into_iter().next()
    };
    let (k, fs, uuid) = found
        .ok_or_else(|| format!("no filesystem on {kname} (bp disk format {kname} makes one)"))?;
    if !KEEP_FS.contains(&fs.as_str()) {
        return Err(format!(
            "{k} holds {fs}; bp mounts xfs, ext4 and btrfs data disks"
        ));
    }
    Ok((k, fs, uuid))
}

/// `bp disk mount DISK [PATH]`: mount the filesystem a disk already has, by UUID in
/// /etc/fstab (nofail), without touching what is on it.
pub fn run_mount(c: &Ctx, disk: &Option<String>, mount: &Option<String>) -> Result<u8, String> {
    let m = c.machine();
    let mut f = Fill::new(c);
    let disk = f.pick(
        disk,
        "disk",
        "disks with a filesystem that isn't mounted",
        unmounted_items(&m, c.host),
        None,
    )?;
    let mp = match mount {
        Some(mp) => mp.clone(),
        None if ask::can_ask(c) => {
            f.text_raw("mount point", "Mount it at", Some(&next_mount(c, &m)))?
        }
        None => next_mount(c, &m),
    };
    f.done();
    c.execute(&plan_mount(c, &m, &disk, &mp)?)
}

pub fn plan_mount(c: &Ctx, m: &Machine, disk: &str, mp: &str) -> Result<Plan, String> {
    let d = safety::resolve(m, c.host, disk)?;
    let disk_k = m
        .block
        .devs
        .get(&d.kname)
        .and_then(|x| {
            if x.is_part() {
                x.parents.first().cloned()
            } else {
                None
            }
        })
        .unwrap_or_else(|| d.kname.clone());
    if let Some(s) = safety::system_use(m, &disk_k) {
        return Err(format!("{disk_k} is this box's system disk ({s})"));
    }
    if let Some(a) = safety::arrays_using(m, &disk_k).first() {
        return Err(format!("{disk_k} is in array {a}"));
    }
    let (k, fs, uuid) = sole_fs(m, c.host, &d.kname)?;
    if let Some(mt) = m
        .block
        .mounts
        .iter()
        .find(|mt| mt.dev.as_deref() == Some(k.as_str()))
    {
        return Err(format!("{k} is already mounted at {}", mt.target));
    }
    if uuid.is_empty() {
        return Err(format!("{k} has no filesystem UUID to put in /etc/fstab"));
    }
    super::check_mountpoint(mp)?;
    if m.block.mounts.iter().any(|mt| mt.target == mp) {
        return Err(format!("something is already mounted at {mp}"));
    }
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    if let Some(l) = fstab.lines().find(|l| {
        !l.trim_start().starts_with('#')
            && l.split_whitespace().next() == Some(&format!("UUID={uuid}"))
    }) {
        return Err(format!(
            "{k} is in /etc/fstab already: {l} (run mount on that path)"
        ));
    }
    if fstab
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && l.split_whitespace().nth(1) == Some(mp))
    {
        return Err(format!("/etc/fstab already has a line for {mp}"));
    }
    let mut p = Plan::new(format!("mount {k} ({fs}) at {mp}"));
    let opts = if fs == "btrfs" {
        "noatime,nofail 0 0"
    } else {
        "defaults,nofail 0 2"
    };
    p.push(Step::Mkdir {
        path: mp.to_string(),
    });
    p.push(Step::AppendLine {
        path: "/etc/fstab".into(),
        line: format!("UUID={uuid} {mp} {fs} {opts}"),
    });
    p.run(&["mount", mp]);
    Ok(p)
}

/// `bp disk unmount DISK`: unmount what is mounted from a data disk (or one
/// partition) and drop its /etc/fstab lines, so it stays unmounted after a reboot. The
/// files stay; `bp disk mount` mounts it again.
pub fn run_unmount(c: &Ctx, disk: &str) -> Result<u8, String> {
    let m = c.machine();
    c.execute(&plan_unmount(c, &m, disk)?)
}

pub fn plan_unmount(c: &Ctx, m: &Machine, disk: &str) -> Result<Plan, String> {
    let d = safety::resolve(m, c.host, disk)?;
    let b = &m.block;
    let disk_k = b
        .devs
        .get(&d.kname)
        .and_then(|x| {
            if x.is_part() {
                x.parents.first().cloned()
            } else {
                None
            }
        })
        .unwrap_or_else(|| d.kname.clone());
    if let Some(s) = safety::system_use(m, &disk_k) {
        return Err(format!(
            "{disk_k} is this box's system disk ({s}); bp leaves its mounts alone"
        ));
    }
    if let Some(a) = safety::arrays_using(m, &disk_k).first() {
        return Err(format!(
            "{disk_k} is in array {a}; unmount the array's volumes with its own commands"
        ));
    }
    let family = safety::with_descendants(b, &d.kname);
    let mut targets: Vec<String> = b
        .mounts
        .iter()
        .filter(|mt| {
            mt.dev
                .as_deref()
                .is_some_and(|k| family.iter().any(|f| f == k))
        })
        .map(|mt| mt.target.clone())
        .collect();
    targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
    targets.dedup();
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    let lines: Vec<&str> = fstab
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect();
    // Its fstab lines: by UUID (lsblk's, else blkid's), or by where it is mounted.
    let mut uuids: Vec<String> = family
        .iter()
        .filter_map(|k| {
            b.devs.get(k)?.uuid.clone().or_else(|| {
                let out = c
                    .host
                    .run_root(&["blkid", "-s", "UUID", "-o", "value", &format!("/dev/{k}")])
                    .filter(|o| o.ok)?;
                Some(out.stdout.trim().to_string()).filter(|u| !u.is_empty())
            })
        })
        .map(|u| format!("UUID={u}"))
        .filter(|f| {
            lines
                .iter()
                .any(|l| l.split_whitespace().next() == Some(f.as_str()))
        })
        .collect();
    for t in &targets {
        let by_uuid = lines.iter().any(|l| {
            l.split_whitespace().nth(1) == Some(t.as_str())
                && uuids
                    .iter()
                    .any(|u| l.split_whitespace().next() == Some(u.as_str()))
        });
        if !by_uuid
            && lines
                .iter()
                .any(|l| l.split_whitespace().nth(1) == Some(t.as_str()))
        {
            uuids.push(t.clone());
        }
    }
    if targets.is_empty() && uuids.is_empty() {
        return Ok(Plan::unchanged(format!(
            "unmount {} (not mounted)",
            d.kname
        )));
    }
    let mut p = Plan::new(format!("unmount {}", d.kname));
    for t in &targets {
        let users = users_of(t);
        if !users.is_empty() {
            p.warn(format!(
                "{t} is in use by {}; the unmount fails until they stop using it",
                users.join(", ")
            ));
        }
        p.run(&["umount", t]);
    }
    for f in uuids {
        p.push(Step::RemoveLines {
            path: "/etc/fstab".into(),
            field: f,
        });
    }
    p.notes.push(format!(
        "the files stay; bp disk mount {} mounts it again",
        d.kname
    ));
    Ok(p)
}

/// Programs using something under `target` (their working directory, root or an open
/// file), as `name (pid N)`, at most 5. Best effort: without root only our own
/// processes can be seen.
pub fn users_of(target: &str) -> Vec<String> {
    let under = |p: &std::path::Path| {
        let s = p.to_string_lossy();
        s == target || s.starts_with(&format!("{}/", target.trim_end_matches('/')))
    };
    let mut out = vec![];
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return out;
    };
    let me = std::process::id().to_string();
    for e in procs.flatten() {
        let pid = e.file_name().to_string_lossy().to_string();
        if !pid.chars().all(|c| c.is_ascii_digit()) || pid == me {
            continue;
        }
        let dir = e.path();
        let mut hit = ["cwd", "root", "exe"]
            .iter()
            .any(|l| std::fs::read_link(dir.join(l)).is_ok_and(|p| under(&p)));
        if !hit {
            if let Ok(fds) = std::fs::read_dir(dir.join("fd")) {
                hit = fds
                    .flatten()
                    .any(|f| std::fs::read_link(f.path()).is_ok_and(|p| under(&p)));
            }
        }
        if hit {
            let name = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
            out.push(format!("{} (pid {pid})", name.trim()));
            if out.len() == 5 {
                break;
            }
        }
    }
    out
}

/// Data disks with a filesystem bp could mount: not the system's, in no array, not
/// mounted.
pub fn unmounted_items(m: &Machine, host: &dyn crate::host::Host) -> Vec<Item> {
    let rows: Vec<Vec<String>> = m
        .inv
        .disks
        .iter()
        .filter(|d| safety::system_use(m, &d.name).is_none())
        .filter(|d| safety::arrays_using(m, &d.name).is_empty())
        .filter_map(|d| {
            let (k, fs, _) = sole_fs(m, host, &d.name).ok()?;
            let mounted = m
                .block
                .mounts
                .iter()
                .any(|mt| mt.dev.as_deref() == Some(k.as_str()));
            (!mounted).then(|| {
                vec![
                    d.name.clone(),
                    crate::render::size(d.size),
                    format!("{fs} on {k}"),
                ]
            })
        })
        .collect();
    ask::rows(rows)
}

/// The first /mnt/diskN that nothing is mounted at and fstab doesn't name.
fn next_mount(c: &Ctx, m: &Machine) -> String {
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    (1..)
        .map(|i| format!("/mnt/disk{i}"))
        .find(|p| {
            !m.block.mounts.iter().any(|mt| mt.target == *p)
                && !fstab
                    .lines()
                    .any(|l| l.split_whitespace().nth(1) == Some(p.as_str()))
        })
        .unwrap_or_default()
}

/// `bp volume mount|unmount PATH`.
pub fn run_volume(c: &Ctx, path: &str, mount: bool, at: Option<&str>) -> Result<u8, String> {
    let m = c.machine();
    c.execute(&if mount {
        match at.filter(|a| a.trim_end_matches('/') != path.trim_end_matches('/')) {
            Some(to) => plan_volume_move(c, &m, path, to)?,
            None => plan_volume_mount(c, &m, path)?,
        }
    } else {
        plan_volume_unmount(c, &m, path)?
    })
}

/// `bp volume move OLD NEW`.
pub fn run_volume_move(c: &Ctx, from: &str, to: &str) -> Result<u8, String> {
    let m = c.machine();
    c.execute(&plan_volume_move(c, &m, from, to)?)
}

/// Where a mount may move to: a full path that isn't the system's, isn't mounted
/// on, has no fstab line, and is missing or an empty folder.
fn check_new_mount(c: &Ctx, m: &Machine, from: &str, to: &str) -> Result<(), String> {
    super::check_mountpoint(to)?;
    let sys = [
        "/proc", "/sys", "/dev", "/run", "/boot", "/etc", "/usr", "/var", "/bin", "/sbin", "/lib",
    ];
    if SYSTEM_MOUNTS.contains(&to)
        || sys
            .iter()
            .any(|s| to == *s || to.starts_with(&format!("{s}/")))
    {
        return Err(format!(
            "{to} belongs to the system; pick a path like /srv/NAME or /mnt/NAME"
        ));
    }
    if m.block.mounts.iter().any(|mt| mt.target == to) {
        return Err(format!("something is already mounted at {to}"));
    }
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    // The volume's own line (at `from`), to tell its leftovers from another's.
    let key = fstab.lines().find_map(|l| {
        let b = l.strip_prefix(crate::plan::UNMOUNTED).unwrap_or(l);
        (!b.trim_start().starts_with('#') && b.split_whitespace().nth(1) == Some(from))
            .then(|| crate::plan::fstab_key(b))
            .flatten()
    });
    for l in fstab.lines() {
        let (b, parked) = match l.strip_prefix(crate::plan::UNMOUNTED) {
            Some(r) => (r, true),
            None => (l, false),
        };
        if b.trim_start().starts_with('#') || b.split_whitespace().nth(1) != Some(to) {
            continue;
        }
        if parked && crate::plan::fstab_key(b) == key {
            continue; // its own leftover from an earlier unmount: replaced
        }
        return Err(if parked {
            format!(
                "bp unmounted another volume from {to} (its line is commented in /etc/fstab); pick another path"
            )
        } else {
            format!("/etc/fstab already has a line for {to}")
        });
    }
    if !c.host.list(to).is_empty() {
        return Err(format!(
            "{to} is a folder with files in it; pick an empty or new one"
        ));
    }
    Ok(())
}

/// What bp knows still points at a mount path: mergerfs branches, snapraid.conf.
fn users_of_path(c: &Ctx, from: &str) -> Vec<String> {
    let mut out = vec![];
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    for l in fstab.lines() {
        let b = l.strip_prefix(crate::plan::UNMOUNTED).unwrap_or(l);
        let f: Vec<&str> = b.split_whitespace().collect();
        if b.trim_start().starts_with('#') || f.len() < 3 || f[2] != "fuse.mergerfs" {
            continue;
        }
        let hit = f[0].split(':').any(|part| {
            let p = part.split('=').next().unwrap_or(part).trim_end_matches('/');
            p == from || p.starts_with(&format!("{from}/")) || crate::detect::glob_match(p, from)
        });
        if hit {
            out.push(format!("the mergerfs pool at {} uses it as a branch", f[1]));
        }
    }
    for conf in ["/etc/snapraid.conf", "/usr/local/etc/snapraid.conf"] {
        let t = c.host.read(conf).unwrap_or_default();
        if t.lines().any(|l| {
            !l.trim_start().starts_with('#')
                && l.split_whitespace()
                    .any(|w| w.trim_end_matches('/') == from || w.starts_with(&format!("{from}/")))
        }) {
            out.push(format!("{conf} names it"));
        }
    }
    out
}

/// `bp volume move OLD NEW` (Change Mount), or mount an unmounted volume elsewhere:
/// its fstab line points at NEW, put back if the new mount fails. A ZFS dataset's
/// `mountpoint` property is set instead.
pub fn plan_volume_move(c: &Ctx, m: &Machine, from: &str, to: &str) -> Result<Plan, String> {
    let from = from.trim_end_matches('/');
    let to = to.trim_end_matches('/');
    if from == to {
        return Ok(Plan::unchanged(format!(
            "move the mount at {from} (same place)"
        )));
    }
    if SYSTEM_MOUNTS.contains(&from) {
        return Err(format!(
            "{from} is part of the running system; bp leaves it alone"
        ));
    }
    check_new_mount(c, m, from, to)?;
    let uses = users_of_path(c, from);
    if !uses.is_empty() {
        return Err(format!(
            "{from} is still used by name: {}; moving it would break that",
            uses.join("; ")
        ));
    }
    let mt = m.block.mounts.iter().find(|mt| mt.target == from);
    if let Some(z) = mt.filter(|mt| mt.fstype == "zfs") {
        let mut p = Plan::new(format!("move {} from {from} to {to}", z.source));
        p.run(&["zfs", "set", &format!("mountpoint={to}"), &z.source]);
        follow_jobs(c, &mut p, from, to);
        return Ok(p);
    }
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    let has_line = fstab.lines().any(|l| {
        let b = l.strip_prefix(crate::plan::UNMOUNTED).unwrap_or(l);
        !b.trim_start().starts_with('#') && b.split_whitespace().nth(1) == Some(from)
    });
    if !has_line {
        return Err(format!(
            "/etc/fstab has no line for {from}, so bp can't move it; mount it with its backend's command"
        ));
    }
    let mut p = Plan::new(format!("move the mount at {from} to {to}"));
    if mt.is_some() {
        let users = users_of(from);
        if !users.is_empty() {
            p.warn(format!(
                "{from} is in use by {}; the unmount fails and nothing changes",
                users.join(", ")
            ));
        }
    }
    p.push(Step::MoveMount {
        from: from.into(),
        to: to.into(),
        mounted: mt.is_some(),
    });
    follow_jobs(c, &mut p, from, to);
    Ok(p)
}

/// Jobs naming the old path (a Btrfs snapshot target) move with it, after the mount.
fn follow_jobs(c: &Ctx, p: &mut Plan, from: &str, to: &str) {
    if let Some(j) = super::schedule::plan_retarget(c, from, to) {
        p.steps.extend(j.steps);
        p.warnings.extend(j.warnings);
        p.notes.extend(j.notes);
    }
}

/// Mount points bp never unmounts: the running system's own.
const SYSTEM_MOUNTS: &[&str] = &["/", "/boot", "/boot/efi", "/usr", "/var", "/home", "/tmp"];

/// `bp volume unmount PATH`: unmount a volume of an array (a Btrfs subvolume, an LV,
/// a filesystem on md or LUKS, a mergerfs pool). Its /etc/fstab line is commented out,
/// not deleted, so it stays unmounted after a reboot and `bp volume mount` puts it
/// back exactly. Busy: the umount fails (never forced or lazy).
pub fn plan_volume_unmount(c: &Ctx, m: &Machine, path: &str) -> Result<Plan, String> {
    let path = path.trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    if SYSTEM_MOUNTS.contains(&path) {
        return Err(format!(
            "{path} is part of the running system; bp leaves it alone"
        ));
    }
    let mounted = m.block.mounts.iter().any(|mt| mt.target == path);
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    let line = fstab
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && l.split_whitespace().nth(1) == Some(path));
    if !mounted && !line {
        return Ok(Plan::unchanged(format!("unmount {path} (not mounted)")));
    }
    let mut p = Plan::new(format!("unmount {path}"));
    if mounted {
        let users = users_of(path);
        if !users.is_empty() {
            p.warn(format!(
                "{path} is in use by {}; the unmount fails until they stop using it",
                users.join(", ")
            ));
        }
        p.run(&["umount", path]);
    }
    if line {
        p.push(Step::CommentLines {
            path: "/etc/fstab".into(),
            field: path.into(),
            off: true,
        });
        p.notes.push(format!(
            "the files stay; bp volume mount {path} mounts it again"
        ));
    } else {
        p.notes
            .push("the files stay; it has no /etc/fstab line".into());
    }
    Ok(p)
}

/// `bp volume mount PATH`: mount again what `bp volume unmount` unmounted (its
/// commented /etc/fstab line comes back), or what /etc/fstab already lists.
pub fn plan_volume_mount(c: &Ctx, m: &Machine, path: &str) -> Result<Plan, String> {
    let path = path.trim_end_matches('/');
    super::check_mountpoint(path)?;
    if m.block.mounts.iter().any(|mt| mt.target == path) {
        return Ok(Plan::unchanged(format!("mount {path} (mounted already)")));
    }
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    let at = |l: &str| l.split_whitespace().nth(1) == Some(path);
    let saved = fstab
        .lines()
        .any(|l| l.strip_prefix(crate::plan::UNMOUNTED).is_some_and(at));
    let live = fstab
        .lines()
        .any(|l| !l.trim_start().starts_with('#') && at(l));
    if !saved && !live {
        return Err(format!(
            "/etc/fstab has no line for {path}; mount it with its backend's command (bp btrfs mount, bp disk mount, ...)"
        ));
    }
    let mut p = Plan::new(format!("mount {path}"));
    // Its line comes back (leftover lines bp commented for it earlier go), then mount.
    p.push(Step::MoveMount {
        from: path.into(),
        to: path.into(),
        mounted: false,
    });
    Ok(p)
}

/// Mount points bp unmounted (commented `#bp-unmounted` in /etc/fstab), with the
/// line's source and options: how the screen finds where a volume was.
pub fn unmounted_lines(fstab: &str) -> Vec<(String, String, String)> {
    fstab
        .lines()
        .filter_map(|l| l.strip_prefix(crate::plan::UNMOUNTED))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            Some((
                f.get(1)?.to_string(),
                f.first()?.to_string(),
                f.get(3).unwrap_or(&"").to_string(),
            ))
        })
        .collect()
}
