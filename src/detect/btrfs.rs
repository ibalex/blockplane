//! Multi-device Btrfs filesystems (Btrfs's own RAID). A single-device Btrfs on md, LVM
//! or LUKS is a layer of that array instead (see `stack_above`), and one on a plain
//! partition is just a filesystem.

use std::collections::BTreeMap;

use crate::detect::Ctx;
use crate::model::{Array, Backend, DiskNode, Health, Member, Volume};

pub fn detect(ctx: &Ctx) -> Vec<Array> {
    let b = &ctx.block;
    let mut by_uuid: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in b.devs.values() {
        if d.fstype.as_deref() == Some("btrfs") {
            if let Some(u) = &d.uuid {
                by_uuid.entry(u.clone()).or_default().push(d.kname.clone());
            }
        }
    }
    // Mounted filesystems are listed in sysfs too, which works without udev data.
    for uuid in ctx.host.list("/sys/fs/btrfs") {
        if uuid.len() != 36 || uuid.matches('-').count() != 4 {
            continue; // "features" and other non-filesystem entries
        }
        let devs = by_uuid.entry(uuid.clone()).or_default();
        for k in ctx.host.list(&format!("/sys/fs/btrfs/{uuid}/devices")) {
            if !devs.contains(&k) {
                devs.push(k);
            }
        }
        devs.sort();
    }
    let mut out = vec![];
    for (uuid, devs) in by_uuid {
        let devs: Vec<String> = devs
            .into_iter()
            .filter(|k| b.devs.contains_key(k))
            .collect();
        let sys = format!("/sys/fs/btrfs/{uuid}");
        let sys_devs = ctx.host.list(&format!("{sys}/devices"));
        // One device left of a RAID filesystem (the others missing) is still an
        // array, a degraded one.
        let degraded_mount = devs
            .iter()
            .flat_map(|k| b.mounts_of(k))
            .any(|m| m.options.split(',').any(|o| o == "degraded"));
        let raid_profile = ctx
            .host
            .list(&format!("{sys}/allocation/data"))
            .iter()
            .any(|e| e.starts_with("raid"));
        if devs.len() < 2 && sys_devs.len() < 2 && !degraded_mount && !raid_profile {
            continue;
        }
        let label = devs
            .iter()
            .find_map(|k| b.devs[k].label.clone())
            .or_else(|| {
                ctx.host
                    .read(&format!("{sys}/label"))
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
            });
        let name = label
            .clone()
            .unwrap_or_else(|| format!("btrfs-{}", &uuid[..8.min(uuid.len())]));
        let profile = |kind: &str| -> Option<String> {
            ctx.host
                .list(&format!("{sys}/allocation/{kind}"))
                .into_iter()
                .find(|e| {
                    matches!(
                        e.as_str(),
                        "single"
                            | "dup"
                            | "raid0"
                            | "raid1"
                            | "raid1c3"
                            | "raid1c4"
                            | "raid10"
                            | "raid5"
                            | "raid6"
                    )
                    // After a profile conversion the old profile's directory can
                    // stay with nothing allocated in it.
                    && ctx
                        .host
                        .read(&format!("{sys}/allocation/{kind}/{e}/total_bytes"))
                        .and_then(|t| t.trim().parse::<u64>().ok())
                        .is_none_or(|t| t > 0)
                })
        };
        let vols = subvolume_mounts(ctx, &devs);
        let mounted = !vols.is_empty();

        let mut problems = vec![];
        let mut health = if mounted { Health::Ok } else { Health::Unknown };
        if !mounted {
            problems.push("not mounted".into());
        }
        if degraded_mount {
            health = Health::Degraded;
            problems.push("mounted with -o degraded (a device is missing)".into());
        }
        if mounted && !sys_devs.is_empty() && sys_devs.len() < devs.len() {
            health = Health::Degraded;
            problems.push(format!(
                "{} of {} devices in use",
                sys_devs.len(),
                devs.len()
            ));
        }
        let members: Vec<DiskNode> = devs
            .iter()
            .map(|k| {
                DiskNode::Member(Member {
                    model: None,
                    serial: None,
                    by_id: None,
                    name: format!("/dev/{}", b.devs[k].name),
                    disk: b.disk_of(k),
                    device: Some(k.clone()),
                    size: Some(b.devs[k].size),
                    state: "device".into(),
                    health: Health::Ok,
                })
            })
            .collect();
        let data = profile("data");
        let meta = profile("metadata");
        let mut layout = match (&data, &meta) {
            (Some(d), Some(m)) if d != m => format!("data {d}, metadata {m}"),
            (Some(d), _) => d.clone(),
            _ => "btrfs".to_string(),
        };
        layout.push_str(&format!(", {} disks", devs.len()));
        let mp = vols
            .iter()
            .filter_map(|v| v.mountpoint.clone())
            .min_by_key(|m| m.len());
        let (size, used) = mp
            .as_ref()
            .and_then(|m| ctx.df.get(m))
            .map(|(s, u)| (Some(*s), Some(*u)))
            .unwrap_or((None, None));
        out.push(Array {
            uuid: None,
            name,
            backends: vec![Backend::Btrfs],
            layers: vec![],
            layout,
            size,
            used,
            health,
            problems,
            last_scrub: None,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: None,
            fragmentation: None,
            mountpoint: mp,
            device: None,
            disks: members,
            volumes: vols,
        });
    }
    out
}

/// Mounted subvolumes of a Btrfs filesystem (any of its devices), one per subvolume.
pub fn subvolume_mounts(ctx: &Ctx, devs: &[String]) -> Vec<Volume> {
    let mut vols: Vec<Volume> = vec![];
    for k in devs {
        for m in ctx.block.mounts_of(k) {
            if m.fstype != "btrfs" {
                continue;
            }
            let sv = m
                .option("subvol")
                .unwrap_or("/")
                .trim_start_matches('/')
                .to_string();
            let name = if sv.is_empty() { "/".to_string() } else { sv };
            if let Some(v) = vols.iter_mut().find(|v| v.name == name) {
                // keep the shortest mount point for a subvolume mounted twice
                if v.mountpoint
                    .as_ref()
                    .is_some_and(|x| m.target.len() < x.len())
                {
                    v.mountpoint = Some(m.target.clone());
                }
                continue;
            }
            vols.push(Volume {
                name,
                kind: "subvolume".into(),
                mountpoint: Some(m.target.clone()),
                used: None,
                size: None,
                fs: Some("btrfs".into()),
                note: None,
            });
        }
    }
    // Subvolumes that aren't mounted: `btrfs subvolume list` through any mount (root).
    if let Some(mp) = vols.iter().find_map(|v| v.mountpoint.clone()) {
        if let Some(out) = ctx
            .host
            .run_root(&["btrfs", "subvolume", "list", &mp])
            .filter(|o| o.ok)
        {
            for l in out.stdout.lines() {
                let f: Vec<&str> = l.split_whitespace().collect();
                let Some(i) = f.iter().position(|w| *w == "path") else {
                    continue;
                };
                let name = f[i + 1..].join(" ");
                let name = name.trim_start_matches("<FS_TREE>/").to_string();
                // Snapshots (bp's and snapper's live in .snapshots) are listed by
                // `bp snapshot ls`, not as volumes.
                let snapshot = name.split('/').any(|part| part == ".snapshots");
                if name.is_empty() || snapshot || vols.iter().any(|v| v.name == name) {
                    continue;
                }
                vols.push(Volume {
                    name,
                    kind: "subvolume".into(),
                    mountpoint: None,
                    used: None,
                    size: None,
                    fs: Some("btrfs".into()),
                    note: None,
                });
            }
        }
    }
    vols.sort_by(|a, b| a.name.cmp(&b.name));
    vols
}
