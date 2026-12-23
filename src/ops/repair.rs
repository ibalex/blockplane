//! Generic repair: the same commands for every array, running the backend's own
//! (`bp replace`, `bp disk offline|online`, `bp rebuild`). Each picks the native bp
//! command for the array's backend, so its checks, plan and confirmation are the
//! native command's; this layer adds no new way to change a disk.

use std::time::{Duration, Instant};

use clap::Args;
use serde_json::json;

use super::Ctx;
use crate::ask::{self, Fill};
use crate::model::{Array, Backend, DiskNode, Member};

#[derive(Args, Debug, Clone)]
#[command(after_help = "Examples:
  bp replace tank sdc sdh       ZFS: zpool replace (sdc may already be gone)
  bp replace data sdc sdh       md (also under LVM or Btrfs): copies a working sdc first
  bp replace backup sdc sdh     Btrfs on disks: btrfs replace
  bp replace                    pick the array, the disk and the new disk
Then: bp rebuild ARRAY --follow")]
pub struct ReplaceArgs {
    /// Array (left out: picked)
    pub array: Option<String>,
    /// The disk to replace (left out: picked)
    pub old: Option<String>,
    /// The new disk (left out: picked from the free disks)
    pub new: Option<String>,
    /// Wipe old signatures on the new disk
    #[arg(long)]
    pub force: bool,
}

#[derive(Args, Debug, Clone)]
pub struct DiskStateArgs {
    /// Array (left out: picked)
    pub array: Option<String>,
    /// The member disk (left out: picked)
    pub disk: Option<String>,
}

#[derive(Args, Debug, Clone)]
#[command(
    after_help = "  bp rebuild             every array: resilver/rebuild state
  bp rebuild tank        tank's
  bp rebuild tank -f     follow it until it ends. Exit code: 0 done, 2 errors or stopped, 1 could not tell"
)]
pub struct RebuildArgs {
    /// Array (left out: every array)
    pub array: Option<String>,
    /// Show progress until the rebuild ends
    #[arg(short, long)]
    pub follow: bool,
}

fn s(v: &str) -> Option<String> {
    Some(v.to_string())
}

/// The array by name, or picked from a list.
fn pick_array(c: &Ctx, f: &mut Fill, given: &Option<String>) -> Result<Array, String> {
    let inv = crate::detect::inventory(c.host);
    let rows = inv
        .arrays
        .iter()
        .map(|a| vec![a.name.clone(), a.backend_label(), a.layout.clone()])
        .collect();
    let name = f.pick(given, "array", "arrays", ask::rows(rows), None)?;
    inv.arrays
        .into_iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("no array {name}; see bp array ls"))
}

fn leaves<'a>(n: &'a DiskNode, out: &mut Vec<&'a Member>) {
    match n {
        DiskNode::Member(m) => out.push(m),
        DiskNode::Group { children, .. } => children.iter().for_each(|c| leaves(c, out)),
    }
}

pub(crate) fn members(a: &Array) -> Vec<&Member> {
    let mut out = vec![];
    a.disks.iter().for_each(|n| leaves(n, &mut out));
    out
}

/// The member a user named: sdc, sdc1, /dev/sdc, a by-id name, a mount path.
fn find_member<'a>(a: &'a Array, given: &str) -> Option<&'a Member> {
    let g = given.trim_start_matches("/dev/");
    let g = g.strip_prefix("disk/by-id/").unwrap_or(g);
    members(a).into_iter().find(|m| {
        m.disk.as_deref() == Some(g)
            || m.device.as_deref() == Some(g)
            || m.by_id
                .as_deref()
                .is_some_and(|b| b.rsplit('/').next() == Some(g))
            || m.name.trim_start_matches("/dev/") == g
            || m.name.rsplit(' ').next() == Some(given)
    })
}

/// A mergerfs branch's mount path from its member line (`sdc /mnt/disk1`).
fn branch_path(m: &Member) -> String {
    m.name.rsplit(' ').next().unwrap_or(&m.name).to_string()
}

/// `bp replace ARRAY OLD NEW`: the backend's replace, then a check that the rebuild
/// really started.
pub fn replace(c: &Ctx, r: &ReplaceArgs) -> Result<u8, String> {
    let mut f = Fill::new(c);
    let a = pick_array(c, &mut f, &r.array)?;
    let code = replace_on(c, &mut f, &a, r)?;
    if code != 0
        || c.exec.dry_run
        || !matches!(
            a.backends.as_slice(),
            [Backend::Zfs | Backend::Mdadm | Backend::Btrfs]
        )
    {
        return Ok(code);
    }
    started(c, &a.name)
}

/// After a replace: wait a few seconds for the resilver/recovery/copy to show, and
/// say so. An md array left degraded with nothing running gets its recovery started.
fn started(c: &Ctx, name: &str) -> Result<u8, String> {
    let say = |msg: String| {
        if !c.json() {
            println!("{msg}");
        }
    };
    let begin = Instant::now();
    let mut kicked = false;
    loop {
        let inv = crate::detect::inventory(c.host);
        let Some(a) = inv.arrays.iter().find(|a| a.name == name) else {
            return Ok(0);
        };
        let st = rebuild_of(c, a)?;
        if st.running {
            say(format!(
                "{}\nFollow it: bp rebuild {name} --follow",
                line(name, &st)
            ));
            return Ok(0);
        }
        if a.health == crate::model::Health::Ok {
            say(format!(
                "{name} is healthy ({})",
                st.last.unwrap_or_else(|| "rebuilt".into())
            ));
            return Ok(0);
        }
        if begin.elapsed() > Duration::from_secs(5) {
            if let ([Backend::Mdadm], Some(dev), false) =
                (a.backends.as_slice(), a.device.as_deref(), kicked)
            {
                let dev = dev.rsplit('/').next().unwrap_or(dev);
                say(format!(
                    "{name} is degraded and not rebuilding; starting the recovery"
                ));
                let _ = c.host.run_change(&[
                    "sh",
                    "-c",
                    &format!("echo recover > /sys/block/{dev}/md/sync_action"),
                ]);
                kicked = true;
            } else if begin.elapsed() > Duration::from_secs(12) {
                say(format!(
                    "{name} is still {} and no rebuild is running; see bp repair {name}",
                    a.health.as_str()
                ));
                return Ok(2);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn replace_on(c: &Ctx, f: &mut Fill, a: &Array, r: &ReplaceArgs) -> Result<u8, String> {
    let (old, new, force) = (r.old.clone(), r.new.clone(), r.force);
    let name = s(&a.name);
    match a.backends.as_slice() {
        [Backend::Zfs] => {
            use super::zfs::{PoolCmd, ZfsCmd};
            super::zfs::run(
                c,
                &ZfsCmd::Pool(PoolCmd::Replace {
                    pool: name,
                    old,
                    new,
                    force,
                }),
            )
        }
        // md, with whatever is on it (LVM, Btrfs, LUKS): the md array is repaired.
        [Backend::Mdadm] => super::mdadm::run(
            c,
            &super::mdadm::MdadmCmd::Replace {
                array: name,
                old,
                new,
                force,
            },
        ),
        [Backend::Btrfs] => {
            use super::btrfs::{BtrfsCmd, DeviceCmd};
            super::btrfs::run(
                c,
                &BtrfsCmd::Device(DeviceCmd::Replace {
                    array: name,
                    old,
                    new,
                    force,
                }),
            )
        }
        [Backend::Lvm] => replace_lvm(c, f, a, old, new, force),
        b if b.contains(&Backend::Snapraid) => {
            use super::snapraid::{DiskCmd, SnapraidCmd};
            // A disk name: the snapraid disk mounted from it.
            super::snapraid::run(
                c,
                &SnapraidCmd::Disk(DiskCmd::Replace { old, new, fs: None }),
            )
        }
        [Backend::Mergerfs] => Err(format!(
            "{} is a mergerfs pool without parity: nothing can rebuild a disk; copy its files to the new disk, then bp mergerfs branch add / remove",
            a.name
        )),
        _ => Err(format!(
            "bp can't replace disks in {} ({})",
            a.name,
            a.backend_label()
        )),
    }
}

/// A volume group on plain disks has no copy to rebuild from: the new disk joins the
/// VG, the data moves over (pvmove, which needs the old disk still readable), and the
/// old one leaves.
fn replace_lvm(
    c: &Ctx,
    f: &mut Fill,
    a: &Array,
    old: Option<String>,
    new: Option<String>,
    force: bool,
) -> Result<u8, String> {
    use super::lvm::{LvmCmd, VgCmd};
    let rows = members(a)
        .iter()
        .map(|m| {
            vec![
                m.device
                    .clone()
                    .or(m.disk.clone())
                    .unwrap_or(m.name.clone()),
                m.state.clone(),
            ]
        })
        .collect();
    let old = f.pick(
        &old,
        "disk",
        &format!("disks of {}", a.name),
        ask::rows(rows),
        None,
    )?;
    let m = c.machine();
    let new = f.pick(&new, "new disk", "free disks", ask::new_devices(&m), None)?;
    f.done();
    let pv = find_member(a, &old)
        .map(|m| {
            m.device
                .clone()
                .or(m.disk.clone())
                .unwrap_or(m.name.clone())
        })
        .ok_or_else(|| format!("{old} is not a PV of {}", a.name))?;
    let steps: Vec<(String, LvmCmd)> = vec![
        (
            format!("bp lvm vg extend {} {new}", a.name),
            LvmCmd::Vg(VgCmd::Extend {
                vg: s(&a.name),
                devices: vec![new.clone()],
                force,
            }),
        ),
        (
            format!("bp lvm pvmove {pv} {new}"),
            LvmCmd::Pvmove {
                device: Some(pv.clone()),
                to: Some(new.clone()),
            },
        ),
        (
            format!("bp lvm vg reduce {} {pv}", a.name),
            LvmCmd::Vg(VgCmd::Reduce {
                vg: s(&a.name),
                device: Some(pv.clone()),
            }),
        ),
    ];
    if c.exec.dry_run {
        println!(
            "replace {pv} in {} with {new}: three steps, each checked when it runs:",
            a.name
        );
        for (shown, _) in &steps {
            println!("  $ {shown}");
        }
        return Ok(0);
    }
    for (_, cmd) in &steps {
        let code = super::lvm::run(c, cmd)?;
        if code != 0 {
            return Ok(code);
        }
    }
    Ok(0)
}

/// `bp disk offline|online ARRAY DISK`.
pub fn set_online(c: &Ctx, r: &DiskStateArgs, online: bool) -> Result<u8, String> {
    let mut f = Fill::new(c);
    let a = pick_array(c, &mut f, &r.array)?;
    let rows = members(&a)
        .iter()
        .map(|m| {
            vec![
                m.disk.clone().unwrap_or_else(|| m.name.clone()),
                m.state.clone(),
            ]
        })
        .collect();
    let disk = f.pick(
        &r.disk,
        "disk",
        &format!("disks of {}", a.name),
        ask::rows(rows),
        None,
    )?;
    let word = if online { "online" } else { "offline" };
    let found = find_member(&a, &disk);
    // A disk taken out of an md array (bp disk offline) is no longer a member; it
    // comes back with mdadm --add.
    if found.is_none() && !(online && a.backends == [Backend::Mdadm]) {
        return Err(format!("{disk} is not a member of {}", a.name));
    }
    let state = found.map(|m| m.state.clone()).unwrap_or_default();
    let dev = found
        .map(|m| {
            m.device
                .clone()
                .or(m.disk.clone())
                .unwrap_or(m.name.clone())
        })
        .unwrap_or_else(|| disk.clone());
    match a.backends.as_slice() {
        [Backend::Zfs] => {
            use super::zfs::{PoolCmd, ZfsCmd};
            let (pool, disk) = (s(&a.name), Some(disk));
            super::zfs::run(
                c,
                &ZfsCmd::Pool(if online {
                    PoolCmd::Online { pool, disk }
                } else {
                    PoolCmd::Offline { pool, disk }
                }),
            )
        }
        [Backend::Mdadm] => {
            use super::mdadm::MdadmCmd;
            if online {
                // A removed member comes back with a rebuild (only what changed when the
                // array has a write-intent bitmap).
                super::mdadm::run(
                    c,
                    &MdadmCmd::Add {
                        array: s(&a.name),
                        device: Some(dev),
                        force: false,
                    },
                )
            } else {
                let st = state.to_lowercase();
                if !matches!(st.as_str(), "faulty" | "removed") {
                    let code = super::mdadm::run(
                        c,
                        &MdadmCmd::Fail {
                            array: s(&a.name),
                            device: Some(dev.clone()),
                            force: false,
                        },
                    )?;
                    if code != 0 || c.exec.dry_run {
                        return Ok(code);
                    }
                }
                super::mdadm::run(
                    c,
                    &MdadmCmd::Remove {
                        array: s(&a.name),
                        device: Some(dev),
                        keep_label: true,
                    },
                )
            }
        }
        [Backend::Btrfs] => Err(format!(
            "Btrfs has no {word} for one device: to take it out for good, bp btrfs device remove {} {dev} (its data moves to the others first); for a dead one, bp replace {} {dev} NEW",
            a.name, a.name
        )),
        [Backend::Mergerfs, ..] if state == "data" || a.backends == [Backend::Mergerfs] => {
            use super::mergerfs::{BranchCmd, MergerfsCmd};
            let pool = a.mountpoint.clone().or(s(&a.name));
            let path = Some(found.map(branch_path).unwrap_or_else(|| disk.clone()));
            super::mergerfs::run(
                c,
                &MergerfsCmd::Branch(if online {
                    BranchCmd::Add {
                        pool,
                        path,
                        fs: None,
                        mount: None,
                    }
                } else {
                    BranchCmd::Remove { pool, path }
                }),
            )
        }
        _ => Err(format!(
            "bp can't take a disk of {} ({}) {word}",
            a.name,
            a.backend_label()
        )),
    }
}

/// One look at a rebuild.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rebuild {
    pub running: bool,
    /// What: resilver, recovery, resync, reshape, replace.
    pub what: String,
    pub percent: Option<f64>,
    /// Time left as the backend estimates it.
    pub left: Option<String>,
    /// The last one's outcome when none runs (`resilvered 1.2T with 0 errors`).
    pub last: Option<String>,
    pub errors: Option<u64>,
}

/// `zpool status` text: the scan line for a resilver.
pub fn zfs_rebuild(text: &str) -> Rebuild {
    let mut scan = String::new();
    let mut on = false;
    for l in text.lines() {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("scan:") {
            on = true;
            scan.push_str(r.trim());
            continue;
        }
        if on {
            if t.contains(':') && !t.contains('%') && !t.contains("scanned") {
                break;
            }
            scan.push(' ');
            scan.push_str(t);
        }
    }
    let words: Vec<&str> = scan.split_whitespace().collect();
    let mut r = Rebuild {
        what: "resilver".into(),
        ..Default::default()
    };
    if scan.starts_with("resilver in progress") {
        r.running = true;
        r.percent = words
            .windows(2)
            .find(|w| w[1].starts_with("done"))
            .and_then(|w| w[0].trim_end_matches('%').parse().ok());
        r.left = words
            .windows(3)
            .find(|w| w[1] == "to" && w[2].starts_with("go"))
            .map(|w| w[0].to_string());
    } else if scan.starts_with("resilvered") {
        r.last = Some(
            scan.split(" on ")
                .next()
                .unwrap_or(&scan)
                .trim()
                .to_string(),
        );
        r.errors = scan
            .split(" with ")
            .nth(1)
            .and_then(|e| e.split_whitespace().next())
            .and_then(|e| e.parse().ok());
    }
    r
}

/// md from /sys: sync_action and sync_completed (`done / total` sectors).
pub fn md_rebuild(action: &str, completed: &str, degraded: &str) -> Rebuild {
    let percent = completed.split_once('/').and_then(|(a, b)| {
        let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (b > 0.0).then(|| a * 100.0 / b)
    });
    let running = matches!(action, "recover" | "resync" | "reshape");
    Rebuild {
        running,
        what: if running {
            action.replace("recover", "recovery")
        } else {
            "rebuild".into()
        },
        percent: if running { percent } else { None },
        last: (!running && degraded.trim() != "0" && !degraded.trim().is_empty())
            .then(|| format!("degraded ({} missing), nothing rebuilding", degraded.trim())),
        ..Default::default()
    }
}

/// `btrfs replace status -1 MOUNT`.
pub fn btrfs_rebuild(text: &str) -> Rebuild {
    let t = text.trim();
    let mut r = Rebuild {
        what: "replace".into(),
        ..Default::default()
    };
    if let Some((p, _)) = t.split_once("% done") {
        r.running = true;
        r.percent = p.split_whitespace().last().and_then(|x| x.parse().ok());
    } else if t.starts_with("Started") && t.contains("finished") {
        r.last = Some("last replace finished".into());
    } else if t.contains("Canceled") || t.contains("canceled") {
        r.last = Some("last replace was canceled".into());
    }
    r.errors = t
        .split(',')
        .filter_map(|p| {
            let p = p.trim();
            p.split_whitespace()
                .next()
                .filter(|_| p.contains("errs"))
                .and_then(|n| n.parse::<u64>().ok())
        })
        .reduce(|a, b| a + b);
    r
}

/// The array's rebuild state, when its backend has one to show.
pub(crate) fn rebuild_state(c: &Ctx, a: &Array) -> Option<Rebuild> {
    rebuild_of(c, a).ok()
}

fn rebuild_of(c: &Ctx, a: &Array) -> Result<Rebuild, String> {
    match a.backends.as_slice() {
        [Backend::Zfs] => Ok(c
            .host
            .run(&["zpool", "status", "-p", &a.name])
            .map(|o| zfs_rebuild(&o.stdout))
            .unwrap_or_default()),
        [Backend::Mdadm] => {
            let dev = a.device.clone().unwrap_or_else(|| a.name.clone());
            let dev = dev.trim_start_matches("/dev/").to_string();
            let dev = dev.rsplit('/').next().unwrap_or(&dev).to_string();
            let r = |f: &str| {
                c.host
                    .read(&format!("/sys/block/{dev}/md/{f}"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            Ok(md_rebuild(
                &r("sync_action"),
                &r("sync_completed"),
                &r("degraded"),
            ))
        }
        [Backend::Btrfs] => match &a.mountpoint {
            Some(mp) => Ok(btrfs_rebuild(
                &c.read(&["btrfs", "replace", "status", "-1", mp])
                    .unwrap_or_default(),
            )),
            None => Err(format!("{} isn't mounted", a.name)),
        },
        [Backend::Lvm] => Err("LVM rebuilds in the md array under it (bp rebuild MD)".into()),
        b if b.contains(&Backend::Snapraid) => Err(
            "SnapRAID rebuilds a disk with snapraid fix, which runs in the foreground (bp snapraid fix -d NAME)".into(),
        ),
        _ => Err("nothing to rebuild".into()),
    }
}

fn line(a: &str, r: &Rebuild) -> String {
    if r.running {
        let pct = r.percent.map(|p| format!(" {p:.1}%")).unwrap_or_default();
        let left = r
            .left
            .as_ref()
            .map(|l| format!(", {l} left"))
            .unwrap_or_default();
        format!("{a}: {}{pct}{left}", r.what)
    } else if let Some(l) = &r.last {
        format!("{a}: no {} running ({l})", r.what)
    } else {
        format!("{a}: no {} running", r.what)
    }
}

fn poll_every() -> Duration {
    std::env::var("BP_POLL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(5))
}

/// `bp rebuild [ARRAY] [--follow]`.
pub fn rebuild(c: &Ctx, r: &RebuildArgs) -> Result<u8, String> {
    let inv = crate::detect::inventory(c.host);
    let arrays: Vec<&Array> = match &r.array {
        Some(n) => vec![
            inv.arrays
                .iter()
                .find(|a| &a.name == n)
                .ok_or_else(|| format!("no array {n}; see bp array ls"))?,
        ],
        None => inv.arrays.iter().collect(),
    };
    if !r.follow {
        let mut out = vec![];
        for a in &arrays {
            match rebuild_of(c, a) {
                Ok(st) => {
                    if c.json() {
                        out.push(json!({"array": a.name, "running": st.running, "what": st.what,
                            "percent": st.percent, "left": st.left, "last": st.last, "errors": st.errors}));
                    } else {
                        println!("{}", line(&a.name, &st));
                    }
                }
                Err(e) if r.array.is_some() => return Err(e),
                Err(_) => {}
            }
        }
        if c.json() {
            super::print_json(json!({"version": crate::model::JSON_VERSION, "rebuilds": out}));
        }
        return Ok(0);
    }
    let Some(a) = arrays.first().filter(|_| arrays.len() == 1) else {
        return Err("--follow needs one array: bp rebuild ARRAY --follow".into());
    };
    use std::io::Write;
    let tty = !c.json() && std::io::IsTerminal::is_terminal(&std::io::stdout());
    let start = Instant::now();
    let mut seen = false;
    let mut last_p: Option<i64> = None;
    loop {
        let st = rebuild_of(c, a)?;
        if st.running {
            seen = true;
            let p = st.percent.map(|p| p.floor() as i64);
            if c.json() {
                if p != last_p {
                    println!(
                        "{}",
                        json!({"type": "progress", "array": a.name, "what": st.what, "percent": st.percent, "left": st.left})
                    );
                }
            } else if tty {
                print!("\r{}   ", line(&a.name, &st));
                let _ = std::io::stdout().flush();
            } else if p != last_p && p.is_none_or(|p| last_p.is_none_or(|l| p - l >= 5)) {
                println!("{}", line(&a.name, &st));
            }
            last_p = p;
        } else {
            if tty && seen {
                println!();
            }
            // Started a moment ago: the backend may not show it yet.
            if !seen && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            let bad = st.errors.is_some_and(|e| e > 0);
            if c.json() {
                println!(
                    "{}",
                    json!({"type": "result", "array": a.name, "ran": seen, "last": st.last, "errors": st.errors})
                );
            } else {
                println!("{}", line(&a.name, &st));
            }
            return Ok(if bad { 2 } else { 0 });
        }
        std::thread::sleep(if start.elapsed() < Duration::from_secs(10) {
            Duration::from_secs(1)
        } else {
            poll_every()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zfs_resilver_lines() {
        let running = "  pool: tank\n state: DEGRADED\n  scan: resilver in progress since Sun Dec 20 10:00:00 2026\n\t1.20T / 3.10T scanned at 500M/s, 900G / 3.10T issued at 400M/s\n\t300G resilvered, 29.03% done, 01:30:00 to go\nconfig:\n";
        let r = zfs_rebuild(running);
        assert!(r.running);
        assert_eq!(r.percent, Some(29.03));
        assert_eq!(r.left.as_deref(), Some("01:30:00"));
        let done = "  scan: resilvered 1.2T in 02:10:00 with 0 errors on Sun Dec 20 12:10:00 2026\nconfig:\n";
        let r = zfs_rebuild(done);
        assert!(!r.running);
        assert_eq!(r.errors, Some(0));
        assert_eq!(
            r.last.as_deref(),
            Some("resilvered 1.2T in 02:10:00 with 0 errors")
        );
        assert_eq!(
            line("tank", &r),
            "tank: no resilver running (resilvered 1.2T in 02:10:00 with 0 errors)"
        );
    }

    #[test]
    fn md_and_btrfs_lines() {
        let r = md_rebuild("recover", "500 / 2000", "1");
        assert!(r.running);
        assert_eq!(r.what, "recovery");
        assert_eq!(r.percent, Some(25.0));
        assert_eq!(line("data", &r), "data: recovery 25.0%");
        let idle = md_rebuild("idle", "none", "1");
        assert!(!idle.running && idle.last.unwrap().contains("degraded"));
        let b = btrfs_rebuild("12.3% done, 0 write errs, 0 uncorr. read errs\n");
        assert!(b.running);
        assert_eq!(b.percent, Some(12.3));
        assert_eq!(b.errors, Some(0));
        assert!(!btrfs_rebuild("Never started\n").running);
    }
}
