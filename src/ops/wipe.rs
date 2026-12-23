//! `bp disk wipe`: make a used data disk free again, so a create can take it.
//!
//! Unmounts what is on it (with `--unmount`), forgets those mounts in fstab and
//! crypttab, closes LUKS mappings, erases the signatures on every partition and on
//! the disk (which removes the partition table), and with `--zero` writes zeros over
//! all of it. It never touches the system's own disk or an array member.

use super::Ctx;
use crate::ask::{self, Fill, Item};
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

pub struct Wipe {
    pub disk: Option<String>,
    pub unmount: bool,
    pub zero: bool,
}

pub fn run(c: &Ctx, a: &Wipe) -> Result<u8, String> {
    let m = c.machine();
    let mut f = Fill::new(c);
    let disk = f.pick(&a.disk, "disk", "disks to wipe", candidates(&m), None)?;
    f.done();
    c.execute(&plan(c, &m, &disk, a.unmount, a.zero)?)
}

/// Disks that can be wiped: not the system's, not in an array, not already empty.
fn candidates(m: &Machine) -> Vec<Item> {
    ask::rows(
        m.inv
            .disks
            .iter()
            .filter(|d| !(d.is_free() && d.used_by.is_empty()))
            .filter(|d| safety::system_use(m, &d.name).is_none())
            .filter(|d| safety::arrays_using(m, &d.name).is_empty())
            .map(|d| {
                let what: Vec<String> = d.used_by.iter().map(|u| u.what.clone()).collect();
                vec![
                    d.name.clone(),
                    crate::render::size(d.size),
                    d.model.clone().unwrap_or_else(|| "-".into()),
                    what.join(", "),
                ]
            })
            .collect(),
    )
}

pub fn plan(c: &Ctx, m: &Machine, arg: &str, unmount: bool, zero: bool) -> Result<Plan, String> {
    let d = safety::resolve(m, c.host, arg)?;
    let b = &m.block;
    let dev = &b.devs[&d.kname];
    if !(dev.is_disk() || dev.typ == "loop") {
        return Err(format!(
            "{} is a {}, not a disk; bp disk wipe takes a whole disk",
            d.kname, dev.typ
        ));
    }
    if let Some(why) = safety::system_use(m, &d.kname) {
        return Err(format!(
            "{} is the system's disk ({why}); bp never wipes it",
            d.kname
        ));
    }
    let arrays = safety::arrays_using(m, &d.kname);
    if !arrays.is_empty() {
        return Err(format!(
            "{} is part of {}; take it out of the array first (or destroy the array)",
            d.kname,
            arrays.join(", ")
        ));
    }
    let family = safety::with_descendants(b, &d.kname);
    // Only partitions and LUKS mappings are handled here; anything else stacked on
    // the disk (LVM, md) is an array or a layer with its own destroy.
    if let Some(other) = family.iter().skip(1).find_map(|k| {
        let x = b.devs.get(k)?;
        (!x.is_part() && x.typ != "crypt").then(|| format!("{k} ({})", x.typ))
    }) {
        return Err(format!(
            "{} holds {other}; remove that first (bp lvm / bp mdadm)",
            d.kname
        ));
    }
    let mounts: Vec<(String, String)> = family
        .iter()
        .flat_map(|k| {
            b.mounts
                .iter()
                .filter(move |mt| mt.dev.as_deref() == Some(k.as_str()))
                .map(move |mt| (k.clone(), mt.target.clone()))
        })
        .collect();
    // At a terminal the typed disk name confirms the unmounts too (listed in the
    // plan), like a destroy's contents; scripts and --yes must say --unmount.
    if !mounts.is_empty() && !unmount && (!ask::can_ask(c) || c.exec.yes) {
        let list: Vec<String> = mounts.iter().map(|(k, t)| format!("{k} at {t}")).collect();
        return Err(format!(
            "{} is mounted: {}; add --unmount to unmount it (and forget it in fstab)",
            d.kname,
            list.join(", ")
        ));
    }
    if !zero && family.len() == 1 && safety::signatures(m, c.host, &d.kname).is_empty() {
        return Ok(Plan::unchanged(format!("wipe {} (already empty)", d.kname)));
    }
    let mut p = Plan::new(format!("wipe {}", d.kname));
    // Deepest mount first.
    let mut targets: Vec<&String> = mounts.iter().map(|(_, t)| t).collect();
    targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
    targets.dedup();
    for t in &targets {
        let users = super::format::users_of(t);
        if !users.is_empty() {
            p.warn(format!(
                "{t} is in use by {}; the unmount fails until they stop using it",
                users.join(", ")
            ));
        }
        p.run(&["umount", t]);
        p.destroys.push(format!(
            "the mount at {t} (unmounted, its fstab line removed)"
        ));
    }
    // fstab and crypttab lines for what's on it, so the next boot doesn't wait for it.
    let mut forget = vec![];
    for k in &family {
        let Some(x) = b.devs.get(k) else { continue };
        if let Some(u) = &x.uuid {
            forget.push(format!("UUID={u}"));
        }
        forget.push(format!("/dev/{k}"));
    }
    // And by mount point: lsblk doesn't always know the UUID (no udev database).
    for t in &targets {
        if !forget.contains(t) {
            forget.push(t.to_string());
        }
    }
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    let crypttab = c.host.read("/etc/crypttab").unwrap_or_default();
    let has = |text: &str, field: &str| {
        text.lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .any(|l| l.split_whitespace().any(|w| w == field))
    };
    let mut forgot_fstab = false;
    for field in &forget {
        if has(&fstab, field) {
            p.push(Step::RemoveLines {
                path: "/etc/fstab".into(),
                field: field.clone(),
            });
            forgot_fstab = true;
        }
        if has(&crypttab, field) {
            p.push(Step::RemoveLines {
                path: "/etc/crypttab".into(),
                field: field.clone(),
            });
        }
    }
    if forgot_fstab && super::systemd_running(c.host) {
        p.run(&["systemctl", "daemon-reload"]);
    }
    // Close LUKS mappings, innermost first.
    for k in family.iter().rev() {
        if let Some(x) = b.devs.get(k).filter(|x| x.typ == "crypt") {
            p.run(&["cryptsetup", "close", &x.name]);
        }
    }
    // Signatures on each partition, then on the disk (that also clears the table).
    let mut gone: Vec<String> = vec![];
    for k in family.iter().skip(1) {
        let Some(x) = b.devs.get(k).filter(|x| x.is_part()) else {
            continue;
        };
        p.run(&["wipefs", "-a", &format!("/dev/{k}")]);
        gone.push(format!(
            "{k}{}",
            x.fstype
                .as_ref()
                .map(|f| format!(" ({f})"))
                .unwrap_or_default()
        ));
    }
    p.run(&["wipefs", "-a", &d.path]);
    if zero {
        let mib = d.size / (1 << 20);
        p.push(Step::Live {
            argv: [
                "dd",
                "if=/dev/zero",
                &format!("of={}", d.path),
                "bs=1M",
                &format!("count={mib}"),
                "oflag=direct",
                "status=progress",
            ]
            .map(String::from)
            .to_vec(),
        });
        p.notes
            .push("--zero writes the whole disk; that takes a while on a big one".into());
    }
    p.destroys.push(format!(
        "everything on {} ({}){}",
        d.kname,
        crate::render::size(d.size),
        if gone.is_empty() {
            String::new()
        } else {
            format!(": {}", gone.join(", "))
        }
    ));
    p.confirm_word = Some(d.kname.clone());
    p.notes.push(format!(
        "{} is free afterwards: bp zfs pool create / bp mdadm create / bp btrfs create can take it",
        d.kname
    ));
    Ok(p)
}
