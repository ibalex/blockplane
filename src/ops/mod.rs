//! Backend commands that change things: `bp zfs`, `bp mdadm`, `bp btrfs`.
//!
//! Each command reads the machine, builds a [`Plan`] (refusing unsafe disks on the
//! way), and hands it to [`plan::execute`], which previews (`--dry-run`), confirms
//! destructive changes and runs it.

pub mod bench;
pub mod btrfs;
pub mod burnin;
pub mod configure;
pub mod diagnose;
pub mod export;
pub mod format;
pub mod luks;
pub mod lvm;
pub mod mdadm;
pub mod mergerfs;
pub mod repair;
pub mod schedule;
pub mod script;
pub mod scrub;
pub mod snapraid;
pub mod snapshot;
pub mod wipe;
pub mod zfs;

use crate::host::Host;
use crate::model::Backend;
use crate::plan::{self, Exec, Plan};
use crate::safety::Machine;

/// What every backend command gets.
pub struct Ctx<'a> {
    pub host: &'a dyn Host,
    pub exec: Exec,
}

impl Ctx<'_> {
    pub fn json(&self) -> bool {
        self.exec.json
    }

    pub fn machine(&self) -> Machine {
        Machine::read(self.host)
    }

    pub fn execute(&self, p: &Plan) -> Result<u8, String> {
        plan::execute(self.host, p, &self.exec)
    }

    /// Run a plan, then show the array as it is now (disks and volumes), so the
    /// result of a create or add is visible right away.
    pub fn execute_and_show(&self, p: &Plan, backend: Backend, name: &str) -> Result<u8, String> {
        let code = self.execute(p)?;
        if code == 0 && p.changed && !self.exec.dry_run && !self.exec.json {
            let m = self.machine();
            if let Some(a) = m.inv.arrays.iter().find(|a| {
                a.name == name
                    && (a.backends.first() == Some(&backend)
                        || a.layers.iter().any(|l| l == backend.as_str()))
            }) {
                let v = crate::render::View {
                    long: false,
                    now: crate::timeutil::now(),
                };
                println!();
                print!(
                    "{}",
                    crate::render::indent(&crate::render::tree(
                        a,
                        &m.inv,
                        crate::render::Side::Both,
                        v
                    ))
                );
            }
        }
        Ok(code)
    }

    /// Fail early, with an install hint, when a backend tool is missing.
    pub fn require(&self, prog: &str) -> Result<(), String> {
        if self.host.has(prog) {
            Ok(())
        } else {
            Err(crate::doctor::hint(self.host, prog))
        }
    }

    /// Run a read-only command and return its stdout, or its error message.
    pub fn read(&self, argv: &[&str]) -> Result<String, String> {
        let out = self
            .host
            .run_root(argv)
            .ok_or_else(|| format!("{} is not installed", argv[0]))?;
        if out.ok {
            Ok(out.stdout)
        } else {
            Err(first_error(&out.stderr, &out.stdout))
        }
    }
}

pub fn first_error(stderr: &str, stdout: &str) -> String {
    let s = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    s.trim().to_string()
}

/// Something a destroy takes with it: a dataset, zvol, subvolume, LV, filesystem.
pub struct Content {
    pub name: String,
    pub kind: String,
    pub used: Option<u64>,
}

impl Content {
    pub fn of(v: &crate::model::Volume) -> Content {
        Content {
            name: v.name.clone(),
            kind: v.kind.clone(),
            used: v.used,
        }
    }
}

/// "2 datasets and 1 zvol holding 1.2T".
pub fn contents_summary(items: &[Content]) -> String {
    let mut kinds: Vec<(&str, usize)> = vec![];
    for i in items {
        match kinds.iter_mut().find(|(k, _)| *k == i.kind) {
            Some((_, n)) => *n += 1,
            None => kinds.push((&i.kind, 1)),
        }
    }
    let parts: Vec<String> = kinds
        .iter()
        .map(|(k, n)| format!("{n} {k}{}", if *n == 1 { "" } else { "s" }))
        .collect();
    let mut s = match parts.len() {
        0 => String::new(),
        1 => parts[0].clone(),
        n => format!("{} and {}", parts[..n - 1].join(", "), parts[n - 1]),
    };
    if items.iter().any(|i| i.used.is_some()) {
        let total: u64 = items.iter().filter_map(|i| i.used).sum();
        s.push_str(&format!(" holding {}", crate::render::size(total)));
    }
    s
}

/// Destroying something that still holds volumes: scripts must say
/// `--recursive`; at a terminal the plan lists everything that goes, and typing the
/// array's name once confirms all of it. Returns whether the contents go too.
pub fn guard_contents(
    c: &Ctx,
    p: &mut Plan,
    owner: &str,
    items: &[Content],
    recursive: bool,
) -> Result<bool, String> {
    if items.is_empty() {
        return Ok(false);
    }
    let summary = contents_summary(items);
    // How to take out just one of them instead (a hint, not a menu branch).
    let hint = items.iter().find_map(|i| {
        let cmd = match i.kind.as_str() {
            "dataset" | "zvol" => format!("bp zfs dataset destroy {}", i.name),
            "subvolume" => format!("bp btrfs subvolume delete {owner} {}", i.name),
            "lv" | "thin LV" => format!("bp lvm lv remove {}", i.name),
            _ => return None,
        };
        Some(format!("to remove only one {}, run e.g. {cmd}", i.kind))
    });
    if !recursive && (!crate::ask::can_ask(c) || c.exec.yes) {
        let names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
        return Err(format!(
            "{owner} still holds {summary}: {}; add --recursive to destroy them too{}",
            names.join(", "),
            hint.map(|h| format!(" ({h})")).unwrap_or_default()
        ));
    }
    p.notes.extend(hint);
    p.destroys.push(format!("{summary}:"));
    for i in items {
        p.destroys.push(format!(
            "  {} ({}{})",
            i.name,
            i.kind,
            i.used
                .map(|u| format!(", {}", crate::render::size(u)))
                .unwrap_or_default()
        ));
    }
    Ok(true)
}

#[cfg(test)]
#[test]
fn summary_words() {
    let c = |n: &str, k: &str, u| Content {
        name: n.into(),
        kind: k.into(),
        used: u,
    };
    let s = contents_summary(&[
        c("a", "dataset", Some(1 << 30)),
        c("b", "dataset", Some(1 << 30)),
        c("v", "zvol", None),
    ]);
    assert!(s.starts_with("2 datasets and 1 zvol holding 2"), "{s}");
}

/// `bp btrfs ls`, `bp snapraid ls`: one backend's arrays, then its volumes, with the
/// same tables and headings as `bp ls`.
pub fn backend_ls(c: &Ctx, b: Backend, arrays: &str, volumes: &str) -> Result<u8, String> {
    use std::io::IsTerminal;
    let m = c.machine();
    let sel: Vec<&crate::model::Array> = m
        .inv
        .arrays
        .iter()
        .filter(|a| a.backends.contains(&b))
        .collect();
    if c.json() {
        let v: Vec<_> = sel
            .iter()
            .flat_map(|a| {
                a.volumes
                    .iter()
                    .map(move |v| crate::render::volume_json(Some(a), v))
            })
            .collect();
        let a: Vec<_> = sel.iter().map(|a| crate::render::array_json(a)).collect();
        print_json(serde_json::json!({"version": crate::model::JSON_VERSION,
            "arrays": a, "volumes": v}));
        return Ok(0);
    }
    if sel.is_empty() {
        println!(
            "{}",
            crate::render::indent(&format!("no {} arrays\n", b.as_str())).trim_end()
        );
        return Ok(0);
    }
    let tty = std::io::stdout().is_terminal();
    let color = tty && std::env::var_os("NO_COLOR").is_none();
    let mut parts = vec![format!(
        "{arrays}\n{}",
        crate::render::indent(&crate::render::array_table(&sel, color, tty))
    )];
    if sel.iter().any(|a| !a.volumes.is_empty()) {
        parts.push(format!(
            "{volumes}\n{}",
            crate::render::indent(&crate::render::volume_table(&sel, &[], tty))
        ));
    }
    print!("{}", parts.join("\n\n"));
    Ok(0)
}

pub fn print_json(v: serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(&v).unwrap());
}

/// `key=value` arguments into pairs.
pub fn parse_props(args: &[String]) -> Result<Vec<(String, String)>, String> {
    args.iter()
        .map(|a| {
            a.split_once('=')
                .filter(|(k, _)| !k.is_empty())
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .ok_or_else(|| format!("expected property=value, got {a}"))
        })
        .collect()
}

/// Absolute mount points only; bp writes them into fstab.
pub fn check_mountpoint(p: &str) -> Result<(), String> {
    if p.starts_with('/') && !p.contains(char::is_whitespace) && p != "/" {
        Ok(())
    } else {
        Err(format!(
            "mount point must be an absolute path without spaces (not /): {p}"
        ))
    }
}

/// A fresh UUID from the kernel, so fstab lines can be written before mkfs runs.
pub fn new_uuid(host: &dyn Host) -> Result<String, String> {
    host.read("/proc/sys/kernel/random/uuid")
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() == 36)
        .ok_or_else(|| "can't read /proc/sys/kernel/random/uuid".into())
}

/// How this distribution rebuilds its initramfs (so md arrays assemble at boot).
pub fn initramfs_update(host: &dyn Host) -> Option<Vec<&'static str>> {
    if host.has("update-initramfs") {
        Some(vec!["update-initramfs", "-u"])
    } else if host.has("dracut") {
        Some(vec!["dracut", "-f"])
    } else if host.has("mkinitcpio") {
        Some(vec!["mkinitcpio", "-P"])
    } else {
        None
    }
}

/// Whether systemd is the running init (it then needs a reload after fstab edits).
/// sd_booted() checks that /run/systemd/system exists; it can be empty.
pub fn systemd_running(host: &dyn Host) -> bool {
    !host.list("/run/systemd/system").is_empty()
        || host.read("/run/systemd/system").is_some()
        || host.mtime("/run/systemd/system").is_some()
}

/// Steps that grow what sits on a block device that just got bigger: a filesystem
/// (XFS, ext4, Btrfs), an LVM PV, or an open LUKS volume and what is on that.
/// Returns false when there was nothing bp knows how to grow.
pub fn grow_on_top(c: &Ctx, m: &crate::safety::Machine, kname: &str, p: &mut Plan) -> bool {
    let Some(d) = m.block.devs.get(kname) else {
        return false;
    };
    let dev = format!("/dev/{kname}");
    let mount = m
        .block
        .mounts
        .iter()
        .find(|mt| mt.dev.as_deref() == Some(kname))
        .map(|mt| mt.target.clone());
    match d.fstype.as_deref() {
        Some("xfs") => match mount {
            Some(t) => {
                p.run(&["xfs_growfs", &t]);
            }
            None => {
                p.warn(format!(
                    "the XFS on {kname} grows only while mounted: mount it, then xfs_growfs MOUNT"
                ));
            }
        },
        Some("ext4" | "ext3" | "ext2") => {
            if mount.is_none() {
                p.run(&["e2fsck", "-f", "-p", &dev]);
            }
            p.run(&["resize2fs", &dev]);
        }
        Some("btrfs") => match mount {
            Some(t) => {
                let devid = btrfs::devids(c, &t)
                    .into_iter()
                    .find(|(_, _, path)| {
                        let k = path.rsplit('/').next().unwrap_or("");
                        k == kname || k == d.name
                    })
                    .map(|(id, _, _)| id)
                    .unwrap_or(1);
                p.run(&["btrfs", "filesystem", "resize", &format!("{devid}:max"), &t]);
            }
            None => {
                p.warn(format!(
                    "the Btrfs on {kname} grows only while mounted: mount it, then bp btrfs resize"
                ));
            }
        },
        Some("LVM2_member") => {
            p.run(&["pvresize", &dev]);
            p.notes.push(
                "the volume group has the new space; grow an LV into it with lvextend".into(),
            );
        }
        Some("crypto_LUKS") => {
            let Some(open) = d
                .children
                .iter()
                .filter_map(|k| m.block.devs.get(k))
                .find(|k| k.typ == "crypt")
            else {
                p.warn(format!(
                    "the LUKS volume on {kname} isn't open; it grows the next time it is opened"
                ));
                return true;
            };
            p.run(&["cryptsetup", "resize", &open.name]);
            let k = open.kname.clone();
            grow_on_top(c, m, &k, p);
        }
        _ => return false,
    }
    true
}
