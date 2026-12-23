//! md arrays, read from sysfs (/sys/block/mdX/md), which works without root.

use crate::detect::Ctx;
use crate::model::{Array, Backend, DiskNode, Health, Member};

pub fn detect(ctx: &Ctx) -> Vec<Array> {
    let b = &ctx.block;
    let h = ctx.host;
    // mdadm names arrays through /dev/md/<name> links; use that name when there is one.
    let names: Vec<(String, String)> = h
        .list("/dev/md")
        .into_iter()
        .filter_map(|n| {
            h.link(&format!("/dev/md/{n}"))
                .map(|t| (t.rsplit('/').next().unwrap_or("").to_string(), n))
        })
        .collect();
    let mut out = vec![];
    for d in b.devs.values() {
        if !d.kname.starts_with("md")
            || !(d.typ.starts_with("raid") || d.typ == "linear" || d.typ == "md")
        {
            continue;
        }
        let base = format!("/sys/block/{}/md", d.kname);
        let rd = |f: &str| h.read(&format!("{base}/{f}")).map(|s| s.trim().to_string());
        let level = rd("level").unwrap_or_else(|| d.typ.clone());
        let raid_disks: usize = rd("raid_disks").and_then(|s| s.parse().ok()).unwrap_or(0);
        let degraded: usize = rd("degraded").and_then(|s| s.parse().ok()).unwrap_or(0);
        let array_state = rd("array_state").unwrap_or_default();
        let sync_action = rd("sync_action").unwrap_or_default();
        let sync_completed = rd("sync_completed").unwrap_or_default();
        let mismatch: u64 = rd("mismatch_cnt").and_then(|s| s.parse().ok()).unwrap_or(0);

        let mut problems = vec![];
        let mut members = vec![];
        for e in h.list(&base) {
            let Some(dev) = e.strip_prefix("dev-") else {
                continue;
            };
            let state = h
                .read(&format!("{base}/{e}/state"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let (word, health) = member_state(&state);
            let disk = b.disk_of(dev);
            if health != Health::Ok {
                problems.push(format!("{} is {word}", disk.as_deref().unwrap_or(dev)));
            }
            members.push(DiskNode::Member(Member {
                model: None,
                serial: None,
                by_id: None,
                name: format!("/dev/{dev}"),
                disk,
                device: Some(dev.to_string()),
                size: b.devs.get(dev).map(|x| x.size),
                state: word.to_string(),
                health,
            }));
        }
        let count = |st: &str| {
            members
                .iter()
                .filter(|m| matches!(m, DiskNode::Member(x) if x.state == st))
                .count()
        };
        let active = count("active");
        let in_slots = members.len() - count("spare");
        for _ in 0..raid_disks.saturating_sub(in_slots) {
            members.push(DiskNode::Member(Member {
                model: None,
                serial: None,
                by_id: None,
                name: "(missing)".into(),
                disk: None,
                device: None,
                size: None,
                state: "missing".into(),
                health: Health::Faulted,
            }));
        }

        let mut health = Health::Ok;
        if degraded > 0 {
            health = Health::Degraded;
            problems.insert(0, format!("{active} of {raid_disks} disks active"));
        }
        if matches!(array_state.as_str(), "inactive" | "broken" | "clear") {
            health = Health::Faulted;
            problems.insert(0, format!("array is {array_state}"));
        }
        if mismatch > 0 && sync_action == "idle" {
            problems.push(format!("last check found {mismatch} mismatched sectors"));
        }
        let progress = percent(&sync_completed);
        let mut last_scrub = None;
        match sync_action.as_str() {
            "recover" | "resync" | "reshape" => problems.push(
                format!("{sync_action} {}", progress.clone().unwrap_or_default())
                    .trim()
                    .to_string(),
            ),
            "check" | "repair" => {
                last_scrub = Some(
                    format!("in progress {}", progress.unwrap_or_default())
                        .trim()
                        .to_string(),
                )
            }
            _ => {}
        }

        let spares = members
            .iter()
            .filter(|m| matches!(m, DiskNode::Member(x) if x.state == "spare"))
            .count();
        let n = if raid_disks > 0 {
            raid_disks
        } else {
            members.len() - spares
        };
        let mut layout = format!("{level}, {n} disk{}", if n == 1 { "" } else { "s" });
        if spares > 0 {
            layout.push_str(&format!(
                ", {spares} spare{}",
                if spares == 1 { "" } else { "s" }
            ));
        }
        let name = names
            .iter()
            .find(|(k, _)| k == &d.kname)
            .map(|(_, n)| n.clone())
            .unwrap_or_else(|| d.kname.clone());
        out.push(Array {
            uuid: None,
            name,
            backends: vec![Backend::Mdadm],
            layers: vec![],
            layout,
            size: Some(d.size),
            used: None,
            health,
            problems,
            last_scrub,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: None,
            fragmentation: None,
            mountpoint: None,
            device: Some(d.kname.clone()),
            disks: members,
            volumes: vec![],
        });
    }
    out
}

/// sysfs member state is a comma list: in_sync, faulty, spare, write_mostly, blocked ...
fn member_state(s: &str) -> (&'static str, Health) {
    let has = |w: &str| s.split(',').any(|x| x == w);
    if has("faulty") {
        ("faulty", Health::Faulted)
    } else if has("in_sync") {
        ("active", Health::Ok)
    } else if has("spare") {
        ("spare", Health::Ok)
    } else if s.is_empty() {
        ("unknown", Health::Unknown)
    } else {
        ("rebuilding", Health::Degraded)
    }
}

/// `1234 / 5678` (sectors) -> `21%`.
fn percent(s: &str) -> Option<String> {
    let (a, b) = s.split_once('/')?;
    let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    (b > 0.0).then(|| format!("{:.0}%", a * 100.0 / b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states() {
        assert_eq!(member_state("in_sync").0, "active");
        assert_eq!(member_state("faulty,in_sync").0, "faulty");
        assert_eq!(member_state("spare").0, "spare");
        assert_eq!(percent("50 / 200").as_deref(), Some("25%"));
        assert_eq!(percent("none"), None);
    }
}
