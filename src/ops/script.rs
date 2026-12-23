//! `bp config script FILE`: turn a `bp config export` file into a shell script of plain
//! `bp` commands that rebuild the same storage: arrays in the order they depend on each
//! other, each in its own block with its volumes, mounts and schedules. Nothing runs:
//! you read the script, edit it (disks, paths), and run it yourself. Each `bp` command
//! keeps its own checks and asks before it erases a disk.
//!
//! Only settings are used. The records in the file (disks, snapshots, scrubs, copied
//! config files) describe the old box and never go into the script.

use serde_json::Value;

use super::Ctx;
use crate::plan::quote;

/// What this box already has, by name.
#[derive(Default)]
pub struct Have {
    pub arrays: Vec<String>,
    /// Datasets, zvols, subvolumes (`ARRAY/NAME`), LVs (`VG/NAME`).
    pub volumes: Vec<String>,
    pub schedules: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Line {
    /// A `bp` command (without the leading `bp`). `skip` says why it is left commented out.
    Cmd {
        argv: Vec<String>,
        skip: Option<String>,
    },
    Note(String),
}

#[derive(Debug)]
pub struct Block {
    pub title: String,
    pub lines: Vec<Line>,
}

impl Block {
    pub fn new(title: String) -> Block {
        Block {
            title,
            lines: vec![],
        }
    }
    pub fn cmd(&mut self, argv: Vec<String>, skip: Option<&str>) {
        self.lines.push(Line::Cmd {
            argv,
            skip: skip.map(str::to_string),
        });
    }
    pub fn note(&mut self, n: String) {
        self.lines.push(Line::Note(n));
    }
}

const HERE: &str = "already on this box";

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|x| x.to_string()).collect()
}

/// The disk path for a member, and a note when it needs a look before running.
fn disk_for(m: &Value, exists: &dyn Fn(&str) -> bool) -> (String, Option<String>) {
    let by_id = s(m, "by_id");
    if by_id.is_empty() {
        let dev = [s(m, "disk"), s(m, "device")]
            .into_iter()
            .find(|d| !d.is_empty())
            .unwrap_or("CHANGEME");
        let dev = if dev.starts_with('/') {
            dev.to_string()
        } else {
            format!("/dev/{dev}")
        };
        return (
            dev.clone(),
            Some(format!(
                "{} has no stable disk id: check that {dev} is the right disk",
                s(m, "name")
            )),
        );
    }
    let note = (!exists(by_id)).then(|| {
        format!(
            "{} isn't on this box: put one of its disks in its place",
            by_id.rsplit('/').next().unwrap_or(by_id)
        )
    });
    (by_id.to_string(), note)
}

fn members(nodes: &Value) -> Vec<&Value> {
    let mut out = vec![];
    for n in nodes.as_array().into_iter().flatten() {
        if n["type"] == "group" {
            out.extend(members(&n["children"]));
        } else {
            out.push(n);
        }
    }
    out
}

/// Local properties of one dataset from the export's zfs section, as `k=v`.
fn props(doc: &Value, section: &str, name: &str, skip: &[&str]) -> Vec<String> {
    let mut out = vec![];
    for p in doc["zfs"][section].as_array().into_iter().flatten() {
        let prop = s(p, "property");
        // Pool features show their state (active/enabled), which can't be set back.
        if s(p, "name") == name && !skip.contains(&prop) && !prop.starts_with("feature@") {
            out.push(format!("{prop}={}", s(p, "value")));
        }
    }
    out
}

fn with_opts(mut cmd: Vec<String>, flag: &str, opts: Vec<String>) -> Vec<String> {
    for o in opts {
        cmd.push(flag.to_string());
        cmd.push(o);
    }
    cmd
}

/// Resolve members, adding a note for each one that needs a look.
fn disks(b: &mut Block, nodes: &[&Value], exists: &dyn Fn(&str) -> bool) -> Vec<String> {
    nodes
        .iter()
        .map(|m| {
            let (d, note) = disk_for(m, exists);
            if let Some(n) = note {
                b.note(n);
            }
            d
        })
        .collect()
}

fn vols(a: &Value) -> impl Iterator<Item = &Value> {
    a["volumes"].as_array().into_iter().flatten()
}

/// The array a schedule belongs to: its target is the array, a dataset under it, or a
/// path under one of its mounts.
fn schedule_array(doc: &Value, sc: &Value) -> Option<String> {
    let t = sc["target"].as_str().filter(|t| *t != "all")?;
    let under = |base: &str| {
        let base = base.trim_end_matches('/');
        !base.is_empty() && (t == base || t.starts_with(&format!("{base}/")))
    };
    let arrays = doc["arrays"].as_array().into_iter().flatten();
    for a in arrays {
        let name = s(a, "name");
        let mut mounts = vols(a)
            .filter_map(|v| v["mountpoint"].as_str())
            .chain(a["mountpoint"].as_str());
        if under(name) || mounts.any(|m| m.starts_with('/') && under(m)) {
            return Some(name.to_string());
        }
    }
    None
}

/// A mount of the box's own system, which a rebuild leaves alone.
fn system(mp: &str) -> bool {
    mp == "/" || mp == "/boot" || mp.starts_with("/boot/")
}

/// Schedule fields `bp schedule add` takes; anything else is pointed out.
const SCHEDULE_FIELDS: &[&str] = &[
    "id",
    "task",
    "backend",
    "target",
    "when",
    "recursive",
    "keep",
    "max_deleted",
    "percent",
    "fix",
];

fn schedule_cmd(sc: &Value) -> Vec<String> {
    let mut cmd = args(&[
        "schedule",
        "add",
        s(sc, "id"),
        "--task",
        s(sc, "task"),
        "--when",
        s(sc, "when"),
    ]);
    for k in ["target", "backend"] {
        if let Some(v) = sc[k].as_str() {
            cmd.extend([format!("--{k}"), v.to_string()]);
        }
    }
    if sc["recursive"] == true {
        cmd.push("-r".into());
    }
    for k in ["hourly", "daily", "weekly", "monthly"] {
        if let Some(n) = sc["keep"][k].as_u64() {
            cmd.extend([format!("--keep-{k}"), n.to_string()]);
        }
    }
    if let Some(n) = sc["max_deleted"].as_u64() {
        cmd.extend(["--max-deleted".into(), n.to_string()]);
    }
    if let Some(n) = sc["percent"].as_u64() {
        cmd.extend(["--percent".into(), n.to_string()]);
    }
    if sc["fix"] == true {
        cmd.push("--fix".into());
    }
    cmd
}

/// The blocks of the script: one per array (in the order they depend on each other),
/// then schedules for every array.
pub fn blocks(doc: &Value, have: &Have, exists: &dyn Fn(&str) -> bool) -> Vec<Block> {
    let mut arrays: Vec<&Value> = doc["arrays"].as_array().into_iter().flatten().collect();
    // md first: LVM and Btrfs may sit on md arrays.
    arrays.sort_by_key(|a| match a["backends"][0].as_str() {
        Some("mdadm") => 0,
        Some("zfs") => 1,
        Some("btrfs") => 2,
        Some("lvm") => 3,
        _ => 4,
    });
    let md_dev: std::collections::HashMap<&str, &str> = arrays
        .iter()
        .filter(|a| a["backends"][0] == "mdadm")
        .map(|a| (s(a, "device"), s(a, "name")))
        .collect();

    let mut out = vec![];
    // Arrays the script makes, or that are here already: their schedules can run.
    let mut made: Vec<String> = vec![];
    for a in &arrays {
        let name = s(a, "name");
        let backends: Vec<&str> = a["backends"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b.as_str())
            .collect();
        let kind = match backends.as_slice() {
            ["zfs"] => "ZFS pool".to_string(),
            ["mdadm"] => "md array".to_string(),
            ["btrfs"] => "Btrfs".to_string(),
            ["lvm"] => "LVM volume group".to_string(),
            other => other.join(" + "),
        };
        let mut b = Block::new(match s(a, "layout") {
            "" => format!("{kind} {name}"),
            l => format!("{kind} {name} ({l})"),
        });
        let here = have.arrays.iter().any(|x| x == name);
        let skip_create = here.then_some(HERE);
        let vol_skip = |key: &str| have.volumes.iter().any(|x| x == key).then_some(HERE);
        match backends.as_slice() {
            ["zfs"] => {
                let mut layout: Vec<String> = vec![];
                for n in a["disks"].as_array().into_iter().flatten() {
                    if n["type"] == "group" {
                        let g = s(n, "name");
                        // raidz1-0 -> raidz1; logs/cache/spares/special keep their word.
                        let word = match g {
                            "logs" => "log",
                            "spares" => "spare",
                            "cache" | "special" | "dedup" => g,
                            _ => g.rsplit_once('-').map(|(w, _)| w).unwrap_or(g),
                        };
                        layout.push(word.to_string());
                        let m = members(&n["children"]);
                        layout.extend(disks(&mut b, &m, exists));
                    } else {
                        layout.extend(disks(&mut b, &[n], exists));
                    }
                }
                let mut cmd = args(&["zfs", "pool", "create", name]);
                cmd.extend(layout);
                if let Some(mp) = a["mountpoint"].as_str() {
                    cmd.extend(args(&["-m", mp]));
                }
                let cmd = with_opts(cmd, "-o", props(doc, "pool_properties", name, &[]));
                let cmd = with_opts(
                    cmd,
                    "-O",
                    props(doc, "dataset_properties", name, &["mountpoint"]),
                );
                b.cmd(cmd, skip_create);
                for v in vols(a) {
                    let vn = s(v, "name");
                    if vn == name {
                        continue;
                    }
                    if v["kind"] == "zvol" {
                        let size = v["size"].as_u64().unwrap_or(0);
                        let mut cmd = args(&["zfs", "volume", "create", vn, "--size"]);
                        cmd.push(format!("{size}B"));
                        let all = props(doc, "dataset_properties", vn, &["volsize"]);
                        if all.iter().any(|p| p == "refreservation=none") {
                            cmd.push("--sparse".into());
                        }
                        let rest: Vec<String> = all
                            .into_iter()
                            .filter(|p| !p.starts_with("refreservation="))
                            .collect();
                        b.cmd(with_opts(cmd, "-o", rest), vol_skip(vn));
                    } else {
                        let cmd = args(&["zfs", "dataset", "create", vn]);
                        b.cmd(
                            with_opts(cmd, "-o", props(doc, "dataset_properties", vn, &[])),
                            vol_skip(vn),
                        );
                    }
                }
                made.push(name.to_string());
            }
            ["mdadm"] => {
                let level = s(a, "layout")
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches("raid")
                    .to_string();
                let (spares, active): (Vec<&Value>, Vec<&Value>) = members(&a["disks"])
                    .into_iter()
                    .partition(|m| m["state"] == "spare");
                let mut cmd = args(&["mdadm", "create", name, "--level", &level]);
                cmd.extend(disks(&mut b, &active, exists));
                for sp in disks(&mut b, &spares, exists) {
                    cmd.extend(["--spare".to_string(), sp]);
                }
                b.cmd(cmd, skip_create);
                let layers: Vec<&str> = a["layers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|l| l.as_str())
                    .collect();
                if layers == ["btrfs"] {
                    b.cmd(
                        args(&["btrfs", "create", &format!("/dev/md/{name}"), "-L", name]),
                        skip_create,
                    );
                    b.note(format!(
                        "Btrfs on {name}: add its subvolumes and mounts with bp btrfs subvolume create {name} NAME --mount PATH"
                    ));
                } else if !layers.is_empty() && !layers.contains(&"lvm") {
                    b.note(format!(
                        "{} on top of {name} isn't in this script: set it up by hand",
                        layers.join(", ")
                    ));
                }
                made.push(name.to_string());
            }
            ["btrfs"] => {
                let m = members(&a["disks"]);
                let profile = s(a, "layout").split(',').next().unwrap_or("").trim();
                let mut cmd = args(&["btrfs", "create"]);
                cmd.extend(disks(&mut b, &m, exists));
                cmd.extend(args(&["-L", name]));
                if !profile.is_empty() {
                    cmd.extend(args(&["-d", profile, "-m", profile]));
                }
                // The top level's mount, if it was mounted.
                let top = vols(a).find(|v| s(v, "name").trim_matches('/').is_empty());
                if let Some(mp) = top.and_then(|v| v["mountpoint"].as_str()) {
                    cmd.extend(args(&["--mount", mp]));
                }
                b.cmd(cmd, skip_create);
                for v in vols(a) {
                    let sub = s(v, "name").trim_matches('/');
                    if sub.is_empty() {
                        continue;
                    }
                    let mut cmd = args(&["btrfs", "subvolume", "create", name, sub]);
                    if let Some(mp) = v["mountpoint"].as_str() {
                        cmd.extend(args(&["--mount", mp]));
                    }
                    b.cmd(cmd, vol_skip(&format!("{name}/{sub}")));
                }
                made.push(name.to_string());
            }
            ["lvm"] => {
                let mut devs = vec![];
                let mut luks = false;
                for m in members(&a["disks"]) {
                    if s(m, "state").contains("luks") {
                        luks = true;
                    } else if let Some(md) = md_dev.get(s(m, "device")) {
                        devs.push(format!("/dev/md/{md}"));
                    } else {
                        devs.extend(disks(&mut b, &[m], exists));
                    }
                }
                if luks && !here {
                    b.note(format!(
                        "{name}'s PV is on LUKS, which this script doesn't make: format and open it (bp luks format/open), then create the group on /dev/mapper/NAME and remove the # below"
                    ));
                }
                let mut cmd = args(&["lvm", "vg", "create", name]);
                cmd.extend(devs);
                let pv_skip = if here {
                    Some(HERE)
                } else if luks {
                    Some("PV on LUKS, see above")
                } else {
                    None
                };
                b.cmd(cmd, pv_skip);
                for v in vols(a) {
                    let lv = s(v, "name");
                    let size = v["size"].as_u64().unwrap_or(0);
                    let mut cmd = args(&["lvm", "lv", "create", name, lv, "--size"]);
                    cmd.push(format!("{size}b"));
                    match s(v, "fs") {
                        f @ ("xfs" | "ext4" | "btrfs") => {
                            cmd.extend(args(&["--fs", f]));
                            if let Some(mp) = v["mountpoint"].as_str() {
                                cmd.extend(args(&["--mount", mp]));
                            }
                        }
                        "" => {}
                        f => b.note(format!("LV {name}/{lv}: made empty; put {f} on it by hand")),
                    }
                    let skip = vol_skip(&format!("{name}/{lv}")).or(pv_skip.filter(|_| luks));
                    b.cmd(cmd, skip);
                }
                if here || !luks {
                    made.push(name.to_string());
                }
            }
            other => {
                b.note(format!(
                    "{} isn't in this script yet: set it up with bp {}",
                    other.join(" + "),
                    other.first().unwrap_or(&"")
                ));
                if here {
                    made.push(name.to_string());
                }
            }
        }
        // Disk notes don't matter for an array that is here already.
        if here {
            b.lines.retain(|l| {
                !matches!(l, Line::Note(n) if n.contains("stable disk id") || n.contains("isn't on this box"))
            });
        }
        // The old box's own system (/, /boot) isn't rebuilt by a script.
        if let Some(mp) = vols(a)
            .filter_map(|v| v["mountpoint"].as_str())
            .find(|m| system(m))
        {
            b.lines.insert(
                0,
                Line::Note(format!("{name} held the old box's system ({mp}): left out")),
            );
            for l in &mut b.lines {
                if let Line::Cmd {
                    skip: skip @ None, ..
                } = l
                {
                    *skip = Some("old system".into());
                }
            }
            made.retain(|m| m != name);
        }
        out.push(b);
    }

    // Schedules go in their array's block; the rest at the end.
    let mut rest = Block::new("Schedules for every array".into());
    for sc in doc["config"]["schedules"].as_array().into_iter().flatten() {
        let id = s(sc, "id");
        if id.is_empty() {
            continue;
        }
        let array = schedule_array(doc, sc);
        let skip = if have.schedules.iter().any(|x| x == id) {
            Some(HERE.to_string())
        } else {
            array
                .as_ref()
                .filter(|a| !made.contains(a))
                .map(|a| format!("{a} isn't made above"))
        };
        let b = array
            .as_ref()
            .and_then(|a| {
                let i = arrays.iter().position(|x| s(x, "name") == a)?;
                out.get_mut(i)
            })
            .unwrap_or(&mut rest);
        let extra: Vec<&str> = sc
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, _)| k.as_str())
            .filter(|k| !SCHEDULE_FIELDS.contains(k))
            .collect();
        if !extra.is_empty() {
            b.note(format!(
                "schedule {id} also has {} in the file: add that to config.json by hand",
                extra.join(", ")
            ));
        }
        b.lines.push(Line::Cmd {
            argv: schedule_cmd(sc),
            skip,
        });
    }
    if !rest.lines.is_empty() {
        out.push(rest);
    }

    let loose: Vec<String> = doc["standalone_volumes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| !v["mountpoint"].as_str().is_some_and(system))
        .map(|v| {
            format!(
                "{} ({}{})",
                s(v, "name"),
                s(v, "fs"),
                v["mountpoint"]
                    .as_str()
                    .map(|m| format!(" on {m}"))
                    .unwrap_or_default()
            )
        })
        .collect();
    if !loose.is_empty() {
        let mut b = Block::new("Filesystems on single disks".into());
        b.note(format!(
            "not in this script: {}; make them with bp disk format DISK --fs FS --mount PATH",
            loose.join(", ")
        ));
        out.push(b);
    }
    out
}

/// The whole script.
pub fn render(doc: &Value, blocks: &[Block], src: &str, here: &str) -> String {
    let mut t = String::new();
    t.push_str("#!/bin/sh\n");
    t.push_str(&format!("# Made by `bp config script {src}` on {here}.\n"));
    t.push_str(&format!(
        "# From the export of {} at {} (bp {}).\n",
        doc["host"].as_str().unwrap_or("an unnamed box"),
        s(doc, "time"),
        s(doc, "bp_version")
    ));
    t.push_str(
        "#
# Read it before running it. Disks are the by-id paths from the file: change them
# to disks of this box where needed. Each bp command still checks its disks and
# asks before it erases one (add -y after bp to skip that). Lines starting with
# \"# already on this box:\" are left out on purpose. The script stops at the
# first command that fails; fix it and run the rest.
#
# Never in here: the old box's records (snapshots, scrub history, disk list, copies
# of fstab and other files). Each bp command writes its own fstab, crypttab and
# mdadm.conf lines.

set -e
",
    );
    t.push_str(&render_blocks(blocks));
    t
}

/// The blocks alone: each under its `# ==== ... ====` header, blank lines between.
pub fn render_blocks(blocks: &[Block]) -> String {
    let mut t = String::new();
    for b in blocks {
        t.push_str(&format!("\n\n# ==== {} ====\n", b.title));
        for l in &b.lines {
            match l {
                Line::Note(n) => t.push_str(&format!("# note: {n}\n")),
                Line::Cmd { argv, skip } => {
                    let cmd: Vec<String> = argv.iter().map(|a| quote(a)).collect();
                    match skip {
                        Some(why) => t.push_str(&format!("# {why}: bp {}\n", cmd.join(" "))),
                        None => t.push_str(&format!("bp {}\n", cmd.join(" "))),
                    }
                }
            }
        }
    }
    t
}

/// What this box has now.
fn have(c: &Ctx, config: &str) -> Have {
    let inv = crate::detect::inventory(c.host);
    let mut h = Have::default();
    for a in &inv.arrays {
        h.arrays.push(a.name.clone());
        for v in &a.volumes {
            match v.kind.as_str() {
                "dataset" | "zvol" => h.volumes.push(v.name.clone()),
                "subvolume" => h
                    .volumes
                    .push(format!("{}/{}", a.name, v.name.trim_matches('/'))),
                "lv" => h.volumes.push(format!("{}/{}", a.name, v.name)),
                _ => {}
            }
        }
    }
    if let Some(t) = c.host.read(config) {
        if let Ok(cfg) = super::schedule::load(&t) {
            h.schedules = cfg.schedules.into_iter().map(|s| s.id).collect();
        }
    }
    h
}

pub fn run(c: &Ctx, file: &str, output: Option<&str>, config: &str) -> Result<u8, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("could not read {file}: {e}"))?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| format!("{file}: {e}"))?;
    if doc["kind"] != "blockplane-export" {
        return Err(format!("{file} isn't a bp config export"));
    }
    if doc["version"].as_u64() != Some(crate::model::JSON_VERSION as u64) {
        return Err(format!(
            "{file} has export version {}; this bp reads version {}",
            doc["version"],
            crate::model::JSON_VERSION
        ));
    }
    let have = have(c, config);
    let exists = |p: &str| c.host.link(p).is_some();
    let blocks = blocks(&doc, &have, &exists);
    let here = c
        .host
        .read("/proc/sys/kernel/hostname")
        .or_else(|| c.host.read("/etc/hostname"))
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|| "this box".into());
    let script = render(&doc, &blocks, file, &here);
    match output {
        Some(path) => {
            std::fs::write(path, &script).map_err(|e| format!("could not write {path}: {e}"))?;
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            eprintln!("wrote {path}: read it, then run it with sh {path}");
        }
        None => print!("{script}"),
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixed() -> Value {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
        let host = crate::host::FixtureHost::new(&dir);
        let c = Ctx {
            host: &host,
            exec: crate::plan::Exec {
                dry_run: false,
                yes: false,
                json: true,
                no_input: true,
            },
        };
        let mut inv = crate::detect::inventory(&host);
        crate::detect::sort_arrays(&mut inv.arrays);
        let mut doc = super::super::export::export(&c, &inv, "/none", false);
        doc["config"] = serde_json::json!({"version": 1, "schedules": [
            {"id": "snap-media", "task": "snapshot", "backend": "zfs", "target": "tank/media",
             "when": "hourly", "keep": {"hourly": 24}},
            {"id": "scrub-storage", "task": "snapraid-scrub", "target": "storage", "when": "daily"},
            {"id": "check", "task": "check", "when": "daily"}]});
        doc
    }

    fn script(have: &Have, exists: &dyn Fn(&str) -> bool) -> String {
        let doc = mixed();
        render(&doc, &blocks(&doc, have, exists), "box.json", "new")
    }

    fn pos(t: &str, p: &str) -> usize {
        t.find(p).unwrap_or_else(|| panic!("{p} in:\n{t}"))
    }

    #[test]
    fn empty_box_gets_every_command_in_blocks() {
        let t = script(&Have::default(), &|_| true);
        // md before the rest, the pool with its raidz vdev by-id.
        assert!(pos(&t, "\nbp mdadm create data --level 5") < pos(&t, "\nbp zfs pool create tank"));
        assert!(t.contains("raidz1 /dev/disk/by-id/ata-WDC_WD40EFRX-68N32N0_WD-WCC7K0000001 "));
        // Each array's block holds its volumes and schedules.
        let tank = pos(&t, "# ==== ZFS pool tank");
        let next = tank + 1 + t[tank + 1..].find("# ====").unwrap();
        let block = &t[tank..next];
        assert!(block.contains("\nbp zfs dataset create tank/media"));
        assert!(block.contains("--size 107374182400B"));
        assert!(block.contains("\nbp schedule add snap-media --task snapshot --when hourly --target tank/media --backend zfs --keep-hourly 24\n"));
        assert!(t.contains("-L backup -d raid1 -m raid1 --mount /backup"));
        assert!(t.contains("\nbp btrfs create /dev/md/data -L data\n"));
        // LVM on LUKS and mergerfs + SnapRAID are explained and commented out.
        assert!(t.contains("vg0's PV is on LUKS"));
        assert!(t.contains("# PV on LUKS, see above: bp lvm vg create vg0"));
        assert!(t.contains("vg0 held the old box's system (/)"));
        assert!(!t.contains("/boot/efi"));
        assert!(t.contains("# storage isn't made above: bp schedule add scrub-storage"));
        assert!(pos(&t, "# ==== Schedules for every array") < pos(&t, "\nbp schedule add check"));
        assert!(t.starts_with("#!/bin/sh\n"));
        assert!(t.contains("\nset -e\n"));
    }

    #[test]
    fn what_is_here_is_commented_out() {
        let have = Have {
            arrays: vec!["tank".into(), "storage".into()],
            volumes: vec!["tank/media".into()],
            schedules: vec!["snap-media".into()],
        };
        let t = script(&have, &|_| true);
        assert!(t.contains("\n# already on this box: bp zfs pool create tank "));
        assert!(t.contains("\n# already on this box: bp zfs dataset create tank/media"));
        assert!(t.contains("\nbp zfs volume create tank/vm-disk"));
        assert!(t.contains("\n# already on this box: bp schedule add snap-media"));
        // storage exists here, so its schedule can run.
        assert!(t.contains("\nbp schedule add scrub-storage"));
    }

    #[test]
    fn disks_not_here_get_a_note() {
        let t = script(&Have::default(), &|p: &str| !p.contains("WD20EFZX"));
        let note = pos(&t, "# note: ata-WDC_WD20EFZX_S1 isn't on this box");
        assert!(note < pos(&t, "\nbp btrfs create /dev/disk/by-id/ata-WDC_WD20EFZX_S1"));
    }
}
