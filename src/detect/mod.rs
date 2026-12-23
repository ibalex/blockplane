//! Builds the [`Inventory`]: one pass over the machine, shared by `ls`, `disk ls` and
//! (later) `check`.

pub mod block;
mod btrfs;
mod lvm;
mod md;
pub mod pooled;
mod usage;
pub mod zfs;

use std::collections::HashMap;

use crate::host::Host;
use crate::model::{Array, Inventory, Volume};
use block::Block;

/// Shared context for the detectors.
pub struct Ctx<'a> {
    pub host: &'a dyn Host,
    pub block: Block,
    /// Mount point -> (size, used) in bytes, from df.
    pub df: HashMap<String, (u64, u64)>,
    /// Active swap devices (kernel names).
    pub swaps: Vec<String>,
    /// LVM volume groups seen, by name.
    pub vgs: Vec<String>,
}

pub fn inventory(host: &dyn Host) -> Inventory {
    inventory_and_block(host).0
}

/// What `inventory` finds, plus the raw block device graph (for disk safety checks)
/// and the active swap devices.
pub fn inventory_and_block(host: &dyn Host) -> (Inventory, Block, Vec<String>) {
    let mut notes = vec![];
    let block = Block::read(host, &mut notes);
    let df = read_df(host);
    let mut ctx = Ctx {
        host,
        block,
        df,
        swaps: vec![],
        vgs: vec![],
    };
    ctx.swaps = read_swaps(&ctx);

    let mut arrays = vec![];
    arrays.extend(zfs::detect(host, &ctx.block, &mut notes));
    arrays.extend(md::detect(&ctx));
    let vgs = lvm::detect(&ctx, &mut notes);
    ctx.vgs = vgs.iter().map(|a| a.name.clone()).collect();
    arrays.extend(vgs);
    arrays.extend(btrfs::detect(&ctx));
    arrays.extend(pooled::detect(&ctx));

    // md arrays carrying LVM or a filesystem: describe what's on top now that VGs are known.
    for a in arrays.iter_mut() {
        if let (Some(dev), [crate::model::Backend::Mdadm]) =
            (a.device.clone(), a.backends.as_slice())
        {
            let (layers, volumes, mp) = stack_above(&ctx, &dev);
            a.layers = layers;
            a.volumes = volumes;
            a.mountpoint = mp;
            if let Some(m) = &a.mountpoint {
                if let Some((size, used)) = ctx.df.get(m) {
                    a.size = Some(*size);
                    a.used = Some(*used);
                }
            }
        }
    }

    let disks = usage::disks(&ctx, &arrays);
    let volumes = usage::standalone(&ctx, &disks);
    for a in arrays.iter_mut() {
        identify(&ctx.block, &disks, a);
    }
    (
        Inventory {
            arrays,
            disks,
            volumes,
            notes,
        },
        ctx.block,
        ctx.swaps,
    )
}

/// Copy each member's disk identity (model, serial, by-id) into the member, and take
/// the array's id from the members' lsblk UUID (pool GUID, md UUID, Btrfs UUID).
fn identify(b: &Block, disks: &[crate::model::Disk], a: &mut Array) {
    use crate::model::{Backend, DiskNode};
    fn walk(n: &mut DiskNode, b: &Block, disks: &[crate::model::Disk], uuid: &mut Option<String>) {
        match n {
            DiskNode::Group { children, .. } => {
                children.iter_mut().for_each(|c| walk(c, b, disks, uuid))
            }
            DiskNode::Member(m) => {
                if let Some(d) = m
                    .disk
                    .as_ref()
                    .and_then(|d| disks.iter().find(|x| &x.name == d))
                {
                    m.model = d.model.clone();
                    m.serial = d.serial.clone();
                    m.by_id = d.by_id.clone();
                }
                if uuid.is_none() {
                    *uuid = m
                        .device
                        .as_ref()
                        .and_then(|d| b.devs.get(d))
                        .filter(|d| {
                            matches!(
                                d.fstype.as_deref(),
                                Some("zfs_member" | "linux_raid_member" | "btrfs")
                            )
                        })
                        .and_then(|d| d.uuid.clone());
                }
            }
        }
    }
    let mut uuid = None;
    a.disks
        .iter_mut()
        .for_each(|n| walk(n, b, disks, &mut uuid));
    if matches!(
        a.backends.first(),
        Some(Backend::Zfs | Backend::Mdadm | Backend::Btrfs)
    ) {
        a.uuid = a.uuid.take().or(uuid);
    }
}

/// What sits on top of a device: LUKS, LVM, a filesystem. Returns the layer names
/// (bottom first), the volumes, and the main mount point.
pub fn stack_above(ctx: &Ctx, kname: &str) -> (Vec<String>, Vec<Volume>, Option<String>) {
    let b = &ctx.block;
    let mut layers = vec![];
    let mut cur = kname.to_string();
    while let Some(d) = b.devs.get(&cur) {
        match d.fstype.as_deref() {
            Some("crypto_LUKS") => {
                let open = d
                    .children
                    .iter()
                    .find(|c| b.devs.get(*c).is_some_and(|x| x.typ == "crypt"));
                match open {
                    Some(c) => {
                        layers.push("luks".to_string());
                        cur = c.clone();
                        continue;
                    }
                    None => {
                        layers.push("luks (locked)".to_string());
                        break;
                    }
                }
            }
            Some("LVM2_member") => {
                let vg = lvm::vg_of_pv(b, &cur);
                layers.push(match vg {
                    Some(v) => format!("lvm {v}"),
                    None => "lvm".to_string(),
                });
                break;
            }
            Some("btrfs") => {
                layers.push("btrfs".to_string());
                let vols = btrfs::subvolume_mounts(ctx, &[cur.clone()]);
                let mp = vols
                    .iter()
                    .filter_map(|v| v.mountpoint.clone())
                    .min_by_key(|m| m.len());
                return (layers, vols, mp);
            }
            Some("zfs_member") => {
                layers.push("zfs".to_string());
                break;
            }
            Some("swap") => {
                layers.push("swap".to_string());
                break;
            }
            Some(fs) => {
                layers.push(fs.to_string());
                let mp = b.mountpoint(&cur);
                let (size, used) = mp
                    .as_ref()
                    .and_then(|m| ctx.df.get(m))
                    .map(|(s, u)| (Some(*s), Some(*u)))
                    .unwrap_or((None, None));
                let vol = Volume {
                    name: format!("/dev/{}", d.name),
                    kind: "filesystem".into(),
                    fs: Some(layers.join(", ")),
                    note: if mp.is_none() {
                        Some("not mounted".into())
                    } else {
                        None
                    },
                    mountpoint: mp.clone(),
                    used,
                    size,
                };
                return (layers, vec![vol], mp);
            }
            None => break,
        }
    }
    (layers, vec![], None)
}

fn read_df(host: &dyn Host) -> HashMap<String, (u64, u64)> {
    let mut argv = vec!["df", "-B1", "--output=target,size,used"];
    for t in [
        "ext2",
        "ext3",
        "ext4",
        "xfs",
        "btrfs",
        "vfat",
        "f2fs",
        "fuse.mergerfs",
    ] {
        argv.push("-t");
        argv.push(t);
    }
    let mut m = HashMap::new();
    if let Some(o) = host.run(&argv) {
        for l in o.stdout.lines().skip(1) {
            // the target may contain spaces; size and used are the last two fields
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 3 {
                continue;
            }
            let (Ok(size), Ok(used)) = (f[f.len() - 2].parse(), f[f.len() - 1].parse()) else {
                continue;
            };
            m.insert(f[..f.len() - 2].join(" "), (size, used));
        }
    }
    m
}

fn read_swaps(ctx: &Ctx) -> Vec<String> {
    ctx.host
        .read("/proc/swaps")
        .unwrap_or_default()
        .lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .filter_map(|p| ctx.block.resolve(ctx.host, p))
        .collect()
}

/// Simple shell-style glob match supporting `*` and `?`.
pub fn glob_match(pat: &str, s: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pat.chars().collect(), s.chars().collect());
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(sp) = star {
            pi = sp + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Sort arrays by backend order, then name.
pub fn sort_arrays(arrays: &mut [Array]) {
    arrays.sort_by(|a, b| {
        let k = |x: &Array| x.backends.first().map(|b| *b as u8).unwrap_or(99);
        k(a).cmp(&k(b)).then(a.name.cmp(&b.name))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("/mnt/disk*", "/mnt/disk1"));
        assert!(glob_match("/mnt/d?sk1", "/mnt/disk1"));
        assert!(!glob_match("/mnt/disk*", "/mnt/parity1"));
        assert!(glob_match("*", ""));
    }
}
