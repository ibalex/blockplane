//! LVM volume groups. Active LVs and their PVs come from device-mapper in sysfs (no
//! root needed); `vgs` adds size, free space and missing PVs when it can run.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::detect::Ctx;
use crate::detect::block::Block;
use crate::model::{Array, Backend, DiskNode, Health, Member, Volume};

/// Split a device-mapper LVM name (`vg--x-lv`) into VG and LV (`vg-x`, `lv`).
pub fn split_dm_name(name: &str) -> Option<(String, String)> {
    let b = name.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'-' {
            if i + 1 < b.len() && b[i + 1] == b'-' {
                i += 2;
                continue;
            }
            let vg = name[..i].replace("--", "-");
            let lv = name[i + 1..].replace("--", "-");
            return Some((vg, lv));
        }
        i += 1;
    }
    None
}

/// Internal LVs (thin pool data, raid images, ...) that users don't manage directly.
fn is_internal(lv: &str) -> bool {
    let suffixes = [
        "_tmeta", "_tdata", "_mlog", "_cdata", "_cmeta", "_corig", "_vdata", "_vpool", "_pmspare",
    ];
    if suffixes.iter().any(|s| lv.ends_with(s))
        || lv.ends_with("-tpool")
        || lv.ends_with("-real")
        || lv.ends_with("-cow")
    {
        return true;
    }
    ["_rimage_", "_rmeta_", "_mimage_"]
        .iter()
        .any(|p| lv.contains(p))
}

struct Lv {
    kname: String,
    lv: String,
    size: u64,
}

fn lvs_by_vg(ctx: &Ctx) -> BTreeMap<String, Vec<Lv>> {
    let mut m: BTreeMap<String, Vec<Lv>> = BTreeMap::new();
    for d in ctx.block.devs.values() {
        if !d.kname.starts_with("dm-") {
            continue;
        }
        let uuid = ctx
            .host
            .read(&format!("/sys/block/{}/dm/uuid", d.kname))
            .unwrap_or_default();
        if !uuid.trim().starts_with("LVM-") {
            continue;
        }
        let Some((vg, lv)) = split_dm_name(&d.name) else {
            continue;
        };
        m.entry(vg).or_default().push(Lv {
            kname: d.kname.clone(),
            lv,
            size: d.size,
        });
    }
    m
}

/// The VG a PV device belongs to, found through the LVs built on it.
pub fn vg_of_pv(b: &Block, pv: &str) -> Option<String> {
    let d = b.devs.get(pv)?;
    d.children.iter().find_map(|c| {
        let cd = b.devs.get(c)?;
        if cd.kname.starts_with("dm-") && cd.typ == "lvm" {
            split_dm_name(&cd.name).map(|(vg, _)| vg)
        } else {
            None
        }
    })
}

pub fn detect(ctx: &Ctx, notes: &mut Vec<String>) -> Vec<Array> {
    let b = &ctx.block;
    let vgs_info = read_vgs(ctx);
    if vgs_info.is_none()
        && b.devs
            .values()
            .any(|d| d.fstype.as_deref() == Some("LVM2_member"))
    {
        notes.push(
            "LVM size and missing-disk checks need root (vgs); run bp as root or allow sudo".into(),
        );
    }
    let mut out = vec![];
    let pv_list = read_pvs(ctx);
    let mut by_vg = lvs_by_vg(ctx);
    // A volume group with no active LVs yet (just made) is still an array.
    for vg in vgs_info.iter().flat_map(|m| m.keys()) {
        by_vg.entry(vg.clone()).or_default();
    }
    for (vg, lvs) in by_vg {
        // PVs: walk down from every LV through other LVM dm devices.
        let mut pvs: Vec<String> = vec![];
        let mut stack: Vec<String> = lvs.iter().map(|l| l.kname.clone()).collect();
        let lvm_knames: Vec<&String> = lvs.iter().map(|l| &l.kname).collect();
        while let Some(k) = stack.pop() {
            let Some(d) = b.devs.get(&k) else { continue };
            for p in &d.parents {
                if lvm_knames.contains(&p) {
                    stack.push(p.clone());
                } else if !pvs.contains(p) {
                    pvs.push(p.clone());
                }
            }
        }
        // PVs no LV uses yet are only known to LVM itself (pvs, as root).
        for (pv, pv_vg) in &pv_list {
            if *pv_vg == vg {
                let last = pv.rsplit('/').next().unwrap_or(pv);
                if let Some(d) = b.devs.values().find(|d| d.kname == last || d.name == last) {
                    if !pvs.contains(&d.kname) {
                        pvs.push(d.kname.clone());
                    }
                }
            }
        }
        pvs.sort();
        let members: Vec<DiskNode> = pvs
            .iter()
            .map(|p| {
                let d = b.devs.get(p);
                let luks = d.is_some_and(|x| x.typ == "crypt");
                DiskNode::Member(Member {
                    model: None,
                    serial: None,
                    by_id: None,
                    name: format!("/dev/{}", d.map(|x| x.name.as_str()).unwrap_or(p)),
                    disk: b.disks_under(p).into_iter().next(),
                    device: Some(p.clone()),
                    size: d.map(|x| x.size),
                    state: if luks { "pv, luks".into() } else { "pv".into() },
                    health: Health::Ok,
                })
            })
            .collect();
        let visible: Vec<&Lv> = lvs.iter().filter(|l| !is_internal(&l.lv)).collect();
        let volumes = visible
            .iter()
            .map(|l| {
                let (mp, fs) = top_mount(ctx, &l.kname);
                let used = mp.as_ref().and_then(|m| ctx.df.get(m)).map(|(_, u)| *u);
                Volume {
                    name: l.lv.clone(),
                    kind: "lv".into(),
                    mountpoint: mp,
                    used,
                    size: Some(l.size),
                    fs: fs.clone(),
                    note: fs,
                }
            })
            .collect();
        let info = vgs_info.as_ref().and_then(|m| m.get(&vg));
        let mut problems = vec![];
        let health = match info {
            Some(i) if i.missing > 0 => {
                problems.push(format!(
                    "{} PV{} missing",
                    i.missing,
                    if i.missing == 1 { "" } else { "s" }
                ));
                Health::Degraded
            }
            Some(_) => Health::Ok,
            None => Health::Unknown,
        };
        let pv_size: u64 = pvs
            .iter()
            .filter_map(|p| b.devs.get(p))
            .map(|d| d.size)
            .sum();
        let lv_size: u64 = visible.iter().map(|l| l.size).sum();
        let n = info.map(|i| i.pv_count).unwrap_or(pvs.len());
        out.push(Array {
            uuid: None,
            name: vg,
            backends: vec![Backend::Lvm],
            layers: vec![],
            layout: format!(
                "{n} PV{}, {} LV{}",
                if n == 1 { "" } else { "s" },
                visible.len(),
                if visible.len() == 1 { "" } else { "s" }
            ),
            size: Some(info.map(|i| i.size).unwrap_or(pv_size)),
            used: Some(
                info.map(|i| i.size.saturating_sub(i.free))
                    .unwrap_or(lv_size),
            ),
            health,
            problems,
            last_scrub: None,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: None,
            fragmentation: None,
            mountpoint: None,
            device: None,
            disks: members,
            volumes,
        });
    }
    out
}

/// Mount point and filesystem of an LV, following LUKS on top of it.
fn top_mount(ctx: &Ctx, kname: &str) -> (Option<String>, Option<String>) {
    let b = &ctx.block;
    let mut cur = kname.to_string();
    let mut prefix = String::new();
    loop {
        let Some(d) = b.devs.get(&cur) else {
            return (None, None);
        };
        if ctx.swaps.contains(&cur) {
            return (None, Some(format!("{prefix}swap")));
        }
        match d.fstype.as_deref() {
            Some("crypto_LUKS") => match d.children.first() {
                Some(c) => {
                    prefix = "luks, ".into();
                    cur = c.clone();
                }
                None => return (None, Some("luks (locked)".into())),
            },
            Some(fs) => return (b.mountpoint(&cur), Some(format!("{prefix}{fs}"))),
            None => return (None, None),
        }
    }
}

struct VgInfo {
    size: u64,
    free: u64,
    missing: usize,
    pv_count: usize,
}

/// (PV path, VG name) pairs from `pvs` (needs root; empty otherwise).
fn read_pvs(ctx: &Ctx) -> Vec<(String, String)> {
    let Some(o) = ctx
        .host
        .run_root(&["pvs", "--reportformat", "json", "-o", "pv_name,vg_name"])
    else {
        return vec![];
    };
    if !o.ok {
        return vec![];
    }
    let Ok(v) = serde_json::from_str::<Value>(&o.stdout) else {
        return vec![];
    };
    v["report"][0]["pv"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|r| {
                    Some((
                        r.get("pv_name")?.as_str()?.trim().to_string(),
                        r.get("vg_name")?.as_str()?.trim().to_string(),
                    ))
                })
                .filter(|(_, vg)| !vg.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn read_vgs(ctx: &Ctx) -> Option<BTreeMap<String, VgInfo>> {
    let o = ctx.host.run_root(&[
        "vgs",
        "--reportformat",
        "json",
        "--units",
        "b",
        "--nosuffix",
        "-o",
        "vg_name,vg_size,vg_free,vg_missing_pv_count,pv_count",
    ])?;
    if !o.ok {
        return None;
    }
    let v: Value = serde_json::from_str(&o.stdout).ok()?;
    let rows = v.get("report")?.get(0)?.get("vg")?.as_array()?;
    let n = |r: &Value, k: &str| {
        r.get(k)
            .and_then(|x| x.as_str())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    Some(
        rows.iter()
            .filter_map(|r| {
                let name = r.get("vg_name")?.as_str()?.to_string();
                Some((
                    name,
                    VgInfo {
                        size: n(r, "vg_size"),
                        free: n(r, "vg_free"),
                        missing: n(r, "vg_missing_pv_count") as usize,
                        pv_count: n(r, "pv_count") as usize,
                    },
                ))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dm_names() {
        assert_eq!(
            split_dm_name("vg0-root"),
            Some(("vg0".into(), "root".into()))
        );
        assert_eq!(
            split_dm_name("my--vg-my--lv"),
            Some(("my-vg".into(), "my-lv".into()))
        );
        assert_eq!(split_dm_name("noname"), None);
        assert!(is_internal("pool_tdata"));
        assert!(is_internal("data_rimage_0"));
        assert!(!is_internal("data"));
    }
}
