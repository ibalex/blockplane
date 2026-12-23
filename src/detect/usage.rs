//! For every physical disk: what uses it, or that it is free.

use std::collections::HashMap;

use crate::detect::{Ctx, lvm};
use crate::model::{Array, Disk, DiskNode, Partition, Usage, Volume};

pub fn disks(ctx: &Ctx, arrays: &[Array]) -> Vec<Disk> {
    let b = &ctx.block;
    let mut used: HashMap<String, Vec<Usage>> = HashMap::new();

    for a in arrays {
        let label = a
            .backends
            .iter()
            .map(|x| x.as_str())
            .collect::<Vec<_>>()
            .join("+");
        let mut add = |dev: &str, role: Option<String>, state: &str| {
            for base in base_devices(ctx, dev) {
                let what = match &role {
                    Some(r) => format!("{label} {} ({r})", a.name),
                    None => format!("{label} {}", a.name),
                };
                let v = used.entry(base.clone()).or_default();
                if !v.iter().any(|u| u.what == what) {
                    v.push(Usage {
                        device: base,
                        kind: "array".into(),
                        what,
                        inactive: false,
                        state: Some(state.to_string()),
                        array: Some(a.name.clone()),
                        role: role.clone(),
                    });
                }
            }
        };
        // The state goes in its own field (bp disk ls shows it as a column); the
        // description keeps only the role: the vdev, or data / parity.
        fn walk(
            n: &DiskNode,
            group: Option<&str>,
            add: &mut dyn FnMut(&str, Option<String>, &str),
        ) {
            match n {
                DiskNode::Group { name, children, .. } => {
                    children.iter().for_each(|c| walk(c, Some(name), add))
                }
                DiskNode::Member(m) => {
                    if let Some(d) = &m.device {
                        let role = match (group, m.state.as_str()) {
                            (Some(g), _) => Some(g.to_string()),
                            (None, s @ ("data" | "parity" | "spare")) => Some(s.to_string()),
                            _ => None,
                        };
                        add(d, role, &m.state);
                    }
                }
            }
        }
        a.disks.iter().for_each(|n| walk(n, None, &mut add));
    }

    let mut out = vec![];
    for d in b.devs.values().filter(|d| d.is_disk()) {
        let parts: Vec<&crate::detect::block::Dev> = d
            .children
            .iter()
            .filter_map(|c| b.devs.get(c))
            .filter(|c| c.is_part())
            .collect();
        let mut usage = vec![];
        for dev in std::iter::once(d).chain(parts.iter().copied()) {
            match used.get(&dev.kname) {
                Some(u) => usage.extend(u.iter().cloned()),
                None => usage.extend(describe(ctx, &dev.kname)),
            }
        }
        out.push(Disk {
            name: d.kname.clone(),
            by_id: b.best_by_id(&d.kname),
            size: d.size,
            kind: if d.tran.as_deref() == Some("nvme") || d.kname.starts_with("nvme") {
                "nvme".into()
            } else if d.rota {
                "hdd".into()
            } else {
                "ssd".into()
            },
            transport: d.tran.clone(),
            vendor: d
                .vendor
                .clone()
                .filter(|v| !matches!(v.as_str(), "ATA" | "NVMe") && !v.starts_with("0x")),
            model: d.model.clone(),
            serial: d.serial.clone(),
            wwn: d.wwn.clone(),
            firmware: d.rev.clone(),
            used_by: usage,
            partitions: parts
                .iter()
                .map(|p| Partition {
                    name: p.kname.clone(),
                    size: p.size,
                    fstype: p.fstype.clone(),
                    label: p.label.clone(),
                    uuid: p.uuid.clone(),
                    mountpoint: b.mountpoint(&p.kname),
                })
                .collect(),
        });
    }
    out.sort_by_key(|a| natural(&a.name));
    out
}

/// The partitions or disks an array member really sits on, looking through LUKS.
/// Members built on md or LVM return nothing: that lower array accounts for the disks.
fn base_devices(ctx: &Ctx, dev: &str) -> Vec<String> {
    let b = &ctx.block;
    let Some(d) = b.devs.get(dev) else {
        return vec![];
    };
    if d.is_disk() || d.is_part() {
        return vec![dev.to_string()];
    }
    if d.typ == "crypt" {
        return d
            .parents
            .iter()
            .flat_map(|p| base_devices(ctx, p))
            .collect();
    }
    vec![]
}

/// What's on a partition or disk that no array claims.
fn describe(ctx: &Ctx, kname: &str) -> Vec<Usage> {
    let b = &ctx.block;
    let Some(d) = b.devs.get(kname) else {
        return vec![];
    };
    let mk = |kind: &str, what: String, inactive: bool| {
        vec![Usage {
            device: kname.to_string(),
            kind: kind.into(),
            what,
            inactive,
            state: None,
            array: None,
            role: None,
        }]
    };
    if ctx.swaps.contains(&kname.to_string()) {
        return mk("swap", "swap".into(), false);
    }
    let Some(fs) = d.fstype.as_deref() else {
        return vec![];
    };
    match fs {
        "crypto_LUKS" => match d
            .children
            .iter()
            .find(|c| b.devs.get(*c).is_some_and(|x| x.typ == "crypt"))
        {
            Some(c) => {
                let inner = describe(ctx, c);
                let what = inner
                    .first()
                    .map(|u| u.what.clone())
                    .unwrap_or_else(|| "open".into());
                mk("luks", format!("luks: {what}"), false)
            }
            None => mk("luks", "luks (locked)".into(), false),
        },
        "LVM2_member" => match lvm::vg_of_pv(b, kname) {
            Some(vg) => mk("array", format!("lvm {vg} (pv)"), false),
            None => mk(
                "signature",
                "LVM label, no active volume group".into(),
                true,
            ),
        },
        // An exported (or old) pool: lsblk's label is the pool name.
        "zfs_member" => mk(
            "signature",
            match &d.label {
                Some(l) => format!("zfs pool {l}, not imported"),
                None => "zfs label, not in an imported pool".into(),
            },
            true,
        ),
        // A stopped md array: the label is HOST:NAME.
        "linux_raid_member" => mk(
            "signature",
            match d
                .label
                .as_deref()
                .map(|l| l.rsplit(':').next().unwrap_or(l))
            {
                Some(n) => format!("md array {n}, not running"),
                None => "md label, array not running".into(),
            },
            true,
        ),
        "swap" => mk("signature", "swap signature, not active".into(), true),
        _ => match b.mountpoint(kname) {
            Some(m) => mk("filesystem", format!("{fs} {m}"), false),
            None => mk("filesystem", format!("{fs}, not mounted"), false),
        },
    }
}

/// Filesystems and LUKS volumes on disks or partitions that no array uses, as
/// volumes with no array. LVM PVs, swap and stale labels aren't volumes.
pub fn standalone(ctx: &Ctx, disks: &[Disk]) -> Vec<Volume> {
    let b = &ctx.block;
    let mut out = vec![];
    for d in disks {
        let devs: Vec<(&str, &str)> = if d.partitions.is_empty() {
            vec![(d.name.as_str(), "disk")]
        } else {
            d.partitions
                .iter()
                .map(|p| (p.name.as_str(), "partition"))
                .collect()
        };
        for (k, kind) in devs {
            let uses: Vec<&Usage> = d.used_by.iter().filter(|u| u.device == k).collect();
            if !uses
                .iter()
                .any(|u| matches!(u.kind.as_str(), "filesystem" | "luks"))
            {
                continue;
            }
            let Some(dev) = b.devs.get(k) else { continue };
            let (top, fs) = if dev.fstype.as_deref() == Some("crypto_LUKS") {
                match dev
                    .children
                    .iter()
                    .find(|c| b.devs.get(*c).is_some_and(|x| x.typ == "crypt"))
                {
                    Some(c) => {
                        let inner = b.devs.get(c).and_then(|x| x.fstype.clone());
                        if matches!(
                            inner.as_deref(),
                            Some("LVM2_member" | "zfs_member" | "linux_raid_member" | "swap")
                        ) {
                            continue;
                        }
                        let fs = match inner {
                            Some(i) => format!("luks, {i}"),
                            None => "luks".into(),
                        };
                        (c.clone(), fs)
                    }
                    None => (k.to_string(), "luks (locked)".into()),
                }
            } else {
                (k.to_string(), dev.fstype.clone().unwrap_or_default())
            };
            let mp = b.mountpoint(&top);
            let (size, used) = match mp.as_ref().and_then(|m| ctx.df.get(m)) {
                Some((s, u)) => (Some(*s), Some(*u)),
                None => (Some(dev.size), None),
            };
            out.push(Volume {
                name: format!("/dev/{k}"),
                kind: kind.into(),
                mountpoint: mp,
                used,
                size,
                fs: Some(fs),
                note: None,
            });
        }
    }
    out
}

/// Sort key so sdb < sdaa and nvme0n1 < nvme10n1.
fn natural(s: &str) -> (usize, String) {
    let alpha: String = s.chars().take_while(|c| !c.is_ascii_digit()).collect();
    (alpha.len(), s.to_string())
}
