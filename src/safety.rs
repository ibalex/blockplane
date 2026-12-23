//! Disk safety: which devices a new array (or a new member) may take.
//!
//! bp checks what is actually active (arrays, mounts, swap, device-mapper and md
//! holders) and what `wipefs` sees, never the filesystem type label alone. Active
//! use always refuses; old signatures refuse unless `--force`, which wipes them.

use serde::Deserialize;

use crate::detect::{self, block::Block};
use crate::host::Host;
use crate::model::{DiskNode, Inventory};

/// What bp knows about the machine, read once per command.
pub struct Machine {
    pub inv: Inventory,
    pub block: Block,
    pub swaps: Vec<String>,
}

impl Machine {
    pub fn read(host: &dyn Host) -> Machine {
        let (mut inv, block, swaps) = detect::inventory_and_block(host);
        detect::sort_arrays(&mut inv.arrays);
        Machine { inv, block, swaps }
    }
}

/// A block device named on the command line.
#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    /// Kernel name: `sda`, `sda1`, `md127`, `loop3`.
    pub kname: String,
    /// The path bp writes into configs and commands: `/dev/disk/by-id/...` when
    /// there is one, `/dev/md/NAME` for md arrays, else `/dev/KNAME`.
    pub path: String,
    pub size: u64,
    pub typ: String,
    pub rota: bool,
}

/// Find a device from what the user typed: `sda`, `/dev/sda`, a by-id name or path,
/// `md0`, `/dev/md/data`, `/dev/mapper/x`, `/dev/vg/lv`.
pub fn resolve(m: &Machine, host: &dyn Host, arg: &str) -> Result<Device, String> {
    let b = &m.block;
    let kname = if arg.starts_with("/dev/") {
        b.resolve(host, arg)
    } else if b.devs.contains_key(arg) {
        Some(arg.to_string())
    } else if let Some(k) = b.by_id.get(arg) {
        Some(k.clone())
    } else {
        b.resolve(host, &format!("/dev/md/{arg}"))
            .or_else(|| b.resolve(host, &format!("/dev/mapper/{arg}")))
    };
    let kname = kname
        .filter(|k| b.devs.contains_key(k))
        .ok_or_else(|| format!("no device {arg}; see `bp disk ls`"))?;
    let d = &b.devs[&kname];
    Ok(Device {
        path: stable_path(m, host, &kname),
        kname: kname.clone(),
        size: d.size,
        typ: d.typ.clone(),
        rota: d.rota,
    })
}

/// The name to write into commands and configs for a kernel device.
pub fn stable_path(m: &Machine, host: &dyn Host, kname: &str) -> String {
    // md arrays by their /dev/md name: mdadm refuses the long by-id md-name links.
    if kname.starts_with("md") {
        for n in host.list("/dev/md") {
            let p = format!("/dev/md/{n}");
            if m.block.resolve(host, &p).as_deref() == Some(kname) {
                return p;
            }
        }
    }
    if let Some(p) = m.block.best_by_id(kname) {
        return p;
    }
    format!("/dev/{kname}")
}

/// The device and everything built on it (partitions, md, dm, ...).
pub fn with_descendants(b: &Block, kname: &str) -> Vec<String> {
    let mut out = vec![kname.to_string()];
    let mut i = 0;
    while i < out.len() {
        if let Some(d) = b.devs.get(&out[i]) {
            for c in &d.children {
                if !out.contains(c) {
                    out.push(c.clone());
                }
            }
        }
        i += 1;
    }
    out
}

/// Mount points that make a disk the system's own: never wiped or taken.
const SYSTEM_MOUNTS: &[&str] = &["/", "/boot", "/boot/efi", "/efi", "/usr", "/var", "/home"];

/// Why a device (or something on it) belongs to the running system: a system mount
/// or swap. `None` for a data disk.
pub fn system_use(m: &Machine, kname: &str) -> Option<String> {
    for k in with_descendants(&m.block, kname) {
        if m.swaps.contains(&k) {
            return Some(format!("swap on {k}"));
        }
        if let Some(mt) = m.block.mounts.iter().find(|mt| {
            mt.dev.as_deref() == Some(k.as_str()) && SYSTEM_MOUNTS.contains(&mt.target.as_str())
        }) {
            return Some(format!("{k} is mounted at {}", mt.target));
        }
    }
    None
}

/// The arrays a device (or something on it) is a member of.
pub fn arrays_using(m: &Machine, kname: &str) -> Vec<String> {
    let family = with_descendants(&m.block, kname);
    let mut out = vec![];
    for a in &m.inv.arrays {
        let mut hit = false;
        fn walk(n: &DiskNode, family: &[String], hit: &mut bool) {
            match n {
                DiskNode::Group { children, .. } => {
                    children.iter().for_each(|c| walk(c, family, hit))
                }
                DiskNode::Member(mb) => {
                    if mb.device.as_ref().is_some_and(|d| family.contains(d)) {
                        *hit = true;
                    }
                }
            }
        }
        a.disks.iter().for_each(|n| walk(n, &family, &mut hit));
        if hit {
            out.push(format!("{} {}", a.backend_label(), a.name));
        }
    }
    out
}

/// What actively uses a device or anything on it. Empty means bp may take it.
pub fn active_uses(m: &Machine, kname: &str) -> Vec<String> {
    let b = &m.block;
    let mut uses: Vec<String> = vec![];
    let mut add = |s: String| {
        if !uses.contains(&s) {
            uses.push(s);
        }
    };
    let family = with_descendants(b, kname);
    for a in &m.inv.arrays {
        let mut hit = false;
        fn walk(n: &DiskNode, family: &[String], hit: &mut bool) {
            match n {
                DiskNode::Group { children, .. } => {
                    children.iter().for_each(|c| walk(c, family, hit))
                }
                DiskNode::Member(mb) => {
                    if mb.device.as_ref().is_some_and(|d| family.contains(d)) {
                        *hit = true;
                    }
                }
            }
        }
        a.disks.iter().for_each(|n| walk(n, &family, &mut hit));
        if hit {
            add(format!("{} {}", a.backend_label(), a.name));
        }
    }
    for k in &family {
        for mt in b.mounts.iter().filter(|mt| mt.dev.as_deref() == Some(k)) {
            add(format!("mounted at {}", mt.target));
        }
        if m.swaps.contains(k) {
            add("swap".into());
        }
        if k != kname {
            if let Some(d) = b.devs.get(k) {
                if !d.is_part() {
                    add(format!("holds {} ({})", d.name, d.typ));
                }
            }
        }
    }
    uses
}

#[derive(Deserialize)]
struct Wipefs {
    #[serde(default)]
    signatures: Vec<Sig>,
}

#[derive(Deserialize)]
struct Sig {
    device: Option<String>,
    #[serde(rename = "type")]
    typ: Option<String>,
}

/// Old signatures on a device and its partitions: `zfs_member on sdg1`, `gpt on sdg`.
pub fn signatures(m: &Machine, host: &dyn Host, kname: &str) -> Vec<String> {
    let b = &m.block;
    let mut out: Vec<String> = vec![];
    for k in with_descendants(b, kname) {
        let Some(d) = b.devs.get(&k) else { continue };
        if k != kname && !d.is_part() {
            continue;
        }
        if let Some(fs) = &d.fstype {
            out.push(format!("{fs} on {k}"));
        }
        if k != kname {
            continue;
        }
        // wipefs sees partition tables and labels that lsblk (without udev) misses.
        let dev = format!("/dev/{k}");
        if let Some(r) = host.run_root(&["wipefs", "-J", &dev]) {
            if let Ok(w) = serde_json::from_str::<Wipefs>(&r.stdout) {
                for s in w.signatures {
                    let t = s.typ.unwrap_or_else(|| "signature".into());
                    let on = s
                        .device
                        .map(|x| x.trim_start_matches("/dev/").to_string())
                        .unwrap_or_else(|| k.clone());
                    let line = format!("{t} on {on}");
                    if !out.contains(&line)
                        && !out.iter().any(|o| o.starts_with(&format!("{t} on")))
                    {
                        out.push(line);
                    }
                }
            }
        }
    }
    out
}

/// Devices checked for use as new array members.
#[derive(Debug, Default)]
pub struct Checked {
    pub devices: Vec<Device>,
    /// `wipefs -a` steps to run first (with `--force`), partitions before disks.
    pub wipe: Vec<String>,
    pub warnings: Vec<String>,
}

/// Check that every device is free to become part of a new array (or to be added to
/// one). Partitions and whole disks are both accepted.
pub fn check_new(
    m: &Machine,
    host: &dyn Host,
    args: &[String],
    force: bool,
) -> Result<Checked, String> {
    let mut c = Checked::default();
    for a in args {
        let d = resolve(m, host, a)?;
        if let Some(prev) = c.devices.iter().find(|p| {
            with_descendants(&m.block, &p.kname).contains(&d.kname)
                || with_descendants(&m.block, &d.kname).contains(&p.kname)
        }) {
            return Err(format!("{a} is named twice (overlaps {})", prev.kname));
        }
        let uses = active_uses(m, &d.kname);
        if !uses.is_empty() {
            return Err(format!(
                "{} is in use: {}. bp never takes a device that is in use",
                d.kname,
                uses.join(", ")
            ));
        }
        let sigs = signatures(m, host, &d.kname);
        if !sigs.is_empty() {
            if !force {
                return Err(format!(
                    "{} has old signatures ({}). Check that nothing on it is needed; --force wipes them",
                    d.kname,
                    sigs.join(", ")
                ));
            }
            c.warnings.push(format!(
                "wipes old signatures on {}: {}",
                d.kname,
                sigs.join(", ")
            ));
            for k in with_descendants(&m.block, &d.kname).iter().skip(1) {
                if m.block
                    .devs
                    .get(k)
                    .is_some_and(|x| x.is_part() && x.fstype.is_some())
                {
                    c.wipe.push(stable_path(m, host, k));
                }
            }
            c.wipe.push(d.path.clone());
        }
        c.devices.push(d);
    }
    if let (Some(min), Some(max)) = (
        c.devices.iter().map(|d| d.size).min(),
        c.devices.iter().map(|d| d.size).max(),
    ) {
        if max > min + min / 100 {
            c.warnings.push(format!(
                "devices differ in size ({} to {}); redundant layouts use the smallest size on each",
                crate::render::size(min),
                crate::render::size(max)
            ));
        }
    }
    if c.devices.iter().any(|d| d.rota) && c.devices.iter().any(|d| !d.rota) {
        c.warnings.push(
            "mixes spinning disks and SSDs; the array runs at the speed of the slowest".into(),
        );
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::FixtureHost;

    fn machine() -> (FixtureHost, Machine) {
        let h = FixtureHost::new(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mixed"));
        let m = Machine::read(&h);
        (h, m)
    }

    #[test]
    fn resolves_names() {
        let (h, m) = machine();
        let d = resolve(&m, &h, "/dev/sdf").unwrap();
        assert_eq!(
            d.path,
            "/dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000009"
        );
        assert_eq!(resolve(&m, &h, "data").unwrap().kname, "md0");
        assert_eq!(resolve(&m, &h, "md0").unwrap().path, "/dev/md/data");
        assert_eq!(
            resolve(&m, &h, "ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000009")
                .unwrap()
                .kname,
            "sdf"
        );
        assert!(resolve(&m, &h, "sdz").is_err());
    }

    #[test]
    fn refuses_used_and_stale() {
        let (h, m) = machine();
        let e = check_new(&m, &h, &["sda".into()], true).unwrap_err();
        assert!(e.contains("in use: zfs tank"), "{e}");
        let e = check_new(&m, &h, &["nvme0n1".into()], true).unwrap_err();
        assert!(e.contains("mounted at /boot/efi"), "{e}");
        let e = check_new(&m, &h, &["sdg".into()], false).unwrap_err();
        assert!(
            e.contains("zfs_member on sdg1") && e.contains("--force"),
            "{e}"
        );
        let e = check_new(&m, &h, &["sdf".into(), "/dev/sdf".into()], false).unwrap_err();
        assert!(e.contains("twice"), "{e}");
        // The md array's own device carries btrfs and is mounted.
        assert!(check_new(&m, &h, &["md0".into()], true).is_err());
    }

    #[test]
    fn force_wipes() {
        let (h, m) = machine();
        let c = check_new(&m, &h, &["sdf".into(), "sdg".into()], true).unwrap();
        assert_eq!(c.devices.len(), 2);
        assert_eq!(
            c.wipe,
            vec![
                "/dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010-part1",
                "/dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000010",
            ]
        );
    }
}
