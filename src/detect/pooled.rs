//! mergerfs pools and SnapRAID sets. When SnapRAID protects a mergerfs pool's branches,
//! the two are one array (`mergerfs + snapraid`).

use crate::detect::{Ctx, glob_match};
use crate::model::{Array, Backend, DiskNode, Health, Member, Volume};

const SNAPRAID_CONF: &[&str] = &["/etc/snapraid.conf", "/usr/local/etc/snapraid.conf"];

#[derive(Debug, Default, PartialEq)]
pub struct SnapraidConf {
    /// (name, dir)
    pub data: Vec<(String, String)>,
    /// (level name, file path)
    pub parity: Vec<(String, String)>,
    /// Content files; SnapRAID rewrites them at every sync.
    pub content: Vec<String>,
}

pub fn parse_snapraid(text: &str) -> SnapraidConf {
    let mut c = SnapraidConf::default();
    for l in text.lines() {
        let l = l.trim();
        if l.starts_with('#') || l.is_empty() {
            continue;
        }
        let mut f = l.splitn(2, char::is_whitespace);
        let key = f.next().unwrap_or("");
        let rest = f.next().unwrap_or("").trim();
        match key {
            "data" | "disk" => {
                if let Some((n, d)) = rest.split_once(char::is_whitespace) {
                    c.data.push((n.to_string(), d.trim().to_string()));
                }
            }
            "content" => c.content.push(rest.to_string()),
            k if k == "parity" || k.ends_with("-parity") => {
                // split parity: several files separated by commas
                for p in rest.split(',') {
                    c.parity.push((k.to_string(), p.trim().to_string()));
                }
            }
            _ => {}
        }
    }
    c
}

struct Pool {
    target: String,
    /// fsname= from its fstab line (or the mount's source): names the pool.
    options: String,
    branches: Vec<String>,
    policy: Option<String>,
    /// Mounted now; else known from its fstab line, `bad` when that line is live (it
    /// should be mounted) rather than commented out by `bp volume unmount`.
    mounted: bool,
    bad: bool,
}

fn mergerfs_pools(ctx: &Ctx) -> Vec<Pool> {
    let fstab = ctx.host.read("/etc/fstab").unwrap_or_default();
    let fstab_lines: Vec<Vec<String>> = fstab
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|l| {
            l.split_whitespace()
                .map(crate::detect::block::unescape)
                .collect()
        })
        .filter(|f: &Vec<String>| f.len() >= 3)
        .collect();
    let mut out = vec![];
    // Pools that aren't mounted: their fstab line, live or left by `bp volume
    // unmount`, so they stay on the screen with Mount.
    let resting: Vec<(Vec<String>, bool)> = fstab
        .lines()
        .filter_map(|l| match l.strip_prefix(crate::plan::UNMOUNTED) {
            Some(rest) => Some((rest, false)),
            None => (!l.trim_start().starts_with('#')).then_some((l, true)),
        })
        .map(|(l, live)| {
            let f: Vec<String> = l
                .split_whitespace()
                .map(crate::detect::block::unescape)
                .collect();
            (f, live)
        })
        .filter(|(f, _)| f.len() >= 3 && f[2] == "fuse.mergerfs")
        .filter(|(f, _)| {
            !ctx.block
                .mounts
                .iter()
                .any(|m| m.target.trim_end_matches('/') == f[1].trim_end_matches('/'))
        })
        .collect();
    let rest_mounts: Vec<crate::detect::block::Mount> = resting
        .iter()
        .map(|(f, _)| crate::detect::block::Mount {
            target: f[1].clone(),
            source: f[0].clone(),
            fstype: "fuse.mergerfs".into(),
            ..Default::default()
        })
        .collect();
    for m in ctx
        .block
        .mounts
        .iter()
        .filter(|m| m.fstype == "fuse.mergerfs")
        .chain(rest_mounts.iter())
    {
        let rest = resting
            .iter()
            .find(|(f, _)| f[1] == m.target)
            .map(|(_, live)| *live);
        let entry_rest = resting
            .iter()
            .find(|(f, _)| f[1] == m.target)
            .map(|(f, _)| f);
        // Branches: from fstab (the source field), else the mount's source when it looks
        // like a branch list (mergerfs may shorten it, so fstab is preferred).
        let entry = fstab_lines
            .iter()
            .find(|f| f[1].trim_end_matches('/') == m.target.trim_end_matches('/'))
            .or(entry_rest);
        let src = entry
            .map(|f| f[0].clone())
            .or_else(|| {
                m.source
                    .split(':')
                    .all(|p| p.starts_with('/'))
                    .then(|| m.source.clone())
            })
            .or_else(|| {
                rest.is_none()
                    .then(|| branches_xattr(ctx, &m.target))
                    .flatten()
            })
            .unwrap_or_default();
        let policy = entry.and_then(|f| f.get(3)).and_then(|o| {
            o.split(',').find_map(|x| {
                x.strip_prefix("category.create=")
                    .or_else(|| x.strip_prefix("func.create="))
                    .map(|s| s.to_string())
            })
        });
        let mut branches = vec![];
        for part in src.split(':') {
            let path = part.split('=').next().unwrap_or(part).to_string();
            if !path.starts_with('/') {
                continue;
            }
            if path.contains('*') || path.contains('?') {
                let mut hits: Vec<String> = ctx
                    .block
                    .mounts
                    .iter()
                    .map(|x| x.target.clone())
                    .filter(|t| glob_match(&path, t))
                    .collect();
                hits.sort();
                hits.dedup();
                branches.extend(hits);
            } else {
                branches.push(path);
            }
        }
        // fsname= names the pool; a mount shows it as its source.
        let mut options = entry.and_then(|f| f.get(3)).cloned().unwrap_or_default();
        if !options.contains("fsname=") && m.source.starts_with("mergerfs-") {
            options = format!("fsname={}", m.source);
        }
        out.push(Pool {
            target: m.target.clone(),
            options,
            branches,
            policy,
            mounted: rest.is_none(),
            bad: rest == Some(true),
        });
    }
    out
}

/// Ask mergerfs itself through its control file (needs `getfattr` from attr).
fn branches_xattr(ctx: &Ctx, target: &str) -> Option<String> {
    let ctl = format!("{}/.mergerfs", target.trim_end_matches('/'));
    ["user.mergerfs.branches", "user.mergerfs.srcmounts"]
        .iter()
        .find_map(|attr| {
            let o = ctx
                .host
                .run(&["getfattr", "-n", attr, "--only-values", &ctl])?;
            (o.ok && !o.stdout.trim().is_empty()).then(|| o.stdout.trim().to_string())
        })
}

fn member_for(
    ctx: &Ctx,
    name: &str,
    path: &str,
    role: &str,
    problems: &mut Vec<String>,
) -> DiskNode {
    let b = &ctx.block;
    let mount = b.mount_for_path(path);
    // A branch that isn't its own mount point sits on whatever is below (often /).
    let own = mount.filter(|m| m.target != "/");
    let dev = own.and_then(|m| m.dev.clone());
    let disk = dev
        .as_deref()
        .and_then(|d| b.disks_under(d).into_iter().next());
    let (state, health) = if own.is_some() {
        (role.to_string(), Health::Ok)
    } else {
        problems.push(format!("{path} is not mounted"));
        ("not mounted".to_string(), Health::Faulted)
    };
    // Parity is a file; show the directory (normally the parity disk's mount point).
    let shown = if role == "parity" {
        std::path::Path::new(path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(path.to_string())
    } else {
        path.trim_end_matches('/').to_string()
    };
    DiskNode::Member(Member {
        model: None,
        serial: None,
        by_id: None,
        name: if name.is_empty() {
            shown
        } else {
            format!("{name} {shown}")
        },
        size: dev.as_deref().and_then(|d| b.devs.get(d)).map(|d| d.size),
        disk,
        device: dev,
        state,
        health,
    })
}

pub fn detect(ctx: &Ctx) -> Vec<Array> {
    let conf = SNAPRAID_CONF
        .iter()
        .find_map(|p| ctx.host.read(p))
        .map(|t| parse_snapraid(&t));
    let pools = mergerfs_pools(ctx);
    let mut out = vec![];
    let mut snap_used = false;
    let norm = |p: &str| p.trim_end_matches('/').to_string();

    for p in &pools {
        let mut problems = vec![];
        if p.bad {
            problems.push(format!(
                "pool {} is not mounted though /etc/fstab lists it (bp volume mount {})",
                p.target, p.target
            ));
        }
        let snap = conf.as_ref().filter(|c| {
            c.data.iter().any(|(_, d)| {
                p.branches
                    .iter()
                    .any(|br| norm(br) == norm(d) || norm(d).starts_with(&format!("{}/", norm(br))))
            })
        });
        let mut data_nodes = vec![];
        for br in &p.branches {
            let snap_name = snap.and_then(|c| {
                c.data
                    .iter()
                    .find(|(_, d)| {
                        norm(d) == norm(br) || norm(d).starts_with(&format!("{}/", norm(br)))
                    })
                    .map(|(n, _)| n.clone())
            });
            let role = if snap.is_some() && snap_name.is_none() {
                "branch, not in snapraid"
            } else {
                "data"
            };
            data_nodes.push(member_for(
                ctx,
                snap_name.as_deref().unwrap_or(""),
                br,
                role,
                &mut problems,
            ));
        }
        let mut disks = vec![DiskNode::Group {
            name: "data".into(),
            state: None,
            children: data_nodes,
        }];
        let mut backends = vec![Backend::Mergerfs];
        let mut layout = format!("{} branches", p.branches.len());
        let mut last_sync = None;
        if let Some(c) = snap {
            snap_used = true;
            last_sync = c.content.iter().filter_map(|f| ctx.host.mtime(f)).max();
            backends.push(Backend::Snapraid);
            let parity: Vec<DiskNode> = c
                .parity
                .iter()
                .map(|(lvl, f)| member_for(ctx, lvl, f, "parity", &mut problems))
                .collect();
            layout = format!("{} data, {} parity", p.branches.len(), parity.len());
            disks.push(DiskNode::Group {
                name: "parity".into(),
                state: None,
                children: parity,
            });
        }
        let (size, used) = ctx
            .df
            .get(&p.target)
            .map(|(s, u)| (Some(*s), Some(*u)))
            .unwrap_or((None, None));
        let name = crate::ops::mergerfs::pool_name(&p.options, &p.target).to_string();
        out.push(Array {
            uuid: None,
            name,
            backends,
            layers: vec![],
            layout,
            size,
            used,
            health: if problems.is_empty() {
                Health::Ok
            } else {
                Health::Degraded
            },
            problems,
            last_scrub: None,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: last_sync,
            fragmentation: None,
            mountpoint: Some(p.target.clone()),
            device: None,
            disks,
            volumes: vec![Volume {
                name: p.target.clone(),
                kind: "mergerfs".into(),
                mountpoint: p.mounted.then(|| p.target.clone()),
                used,
                size,
                fs: Some("mergerfs".into()),
                note: if p.mounted {
                    p.policy.as_ref().map(|x| format!("create policy {x}"))
                } else {
                    Some("not mounted".into())
                },
            }],
        });
    }

    // SnapRAID without mergerfs over it: its own array.
    if let Some(c) = conf.filter(|_| !snap_used) {
        let mut problems = vec![];
        let data: Vec<DiskNode> = c
            .data
            .iter()
            .map(|(n, d)| member_for(ctx, n, d, "data", &mut problems))
            .collect();
        let parity: Vec<DiskNode> = c
            .parity
            .iter()
            .map(|(l, f)| member_for(ctx, l, f, "parity", &mut problems))
            .collect();
        out.push(Array {
            uuid: None,
            name: "snapraid".into(),
            backends: vec![Backend::Snapraid],
            layers: vec![],
            layout: format!("{} data, {} parity", data.len(), parity.len()),
            size: None,
            used: None,
            health: if problems.is_empty() {
                Health::Ok
            } else {
                Health::Degraded
            },
            problems,
            last_scrub: None,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: c.content.iter().filter_map(|f| ctx.host.mtime(f)).max(),
            fragmentation: None,
            mountpoint: None,
            device: None,
            disks: vec![
                DiskNode::Group {
                    name: "data".into(),
                    state: None,
                    children: data,
                },
                DiskNode::Group {
                    name: "parity".into(),
                    state: None,
                    children: parity,
                },
            ],
            volumes: vec![],
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapraid_conf() {
        let c = parse_snapraid(
            "# comment\nparity /mnt/parity1/snapraid.parity\n2-parity /mnt/p2/a.parity,/mnt/p3/b.parity\ncontent /var/snapraid/content\ndata d1 /mnt/disk1/\ndisk d2 /mnt/disk2\n",
        );
        assert_eq!(
            c.data,
            vec![
                ("d1".into(), "/mnt/disk1/".into()),
                ("d2".into(), "/mnt/disk2".into())
            ]
        );
        assert_eq!(c.parity.len(), 3);
        assert_eq!(c.parity[1], ("2-parity".into(), "/mnt/p2/a.parity".into()));
    }
}
