//! ZFS pools from `zpool list`, `zpool status` and `zfs list`.
//!
//! `zpool status` is read as JSON (`-j`, OpenZFS 2.3+, Debian 13) when the installed
//! version has it, else from its text (`-P`), which has no scripted mode. `zpool list`
//! and `zfs list` use their scripted mode (`-H` tab-separated, `-p` exact numbers):
//! that is already a stable machine format and works on every OpenZFS version.

use crate::detect::block::Block;
use crate::host::Host;
use crate::model::{Array, Backend, DiskNode, Health, Member, Volume};

pub fn detect(host: &dyn Host, block: &Block, notes: &mut Vec<String>) -> Vec<Array> {
    let Some(list) = host.run(&["zpool", "list", "-Hp", "-o", "name,size,alloc,health,frag"])
    else {
        if block
            .devs
            .values()
            .any(|d| d.fstype.as_deref() == Some("zfs_member"))
        {
            notes.push(format!(
                "disks carry ZFS labels but {}",
                crate::doctor::hint(host, "zpool")
            ));
        }
        return vec![];
    };
    if !list.ok {
        if !list.stderr.contains("no pools available") && !list.stderr.trim().is_empty() {
            notes.push(format!("zpool list failed: {}", list.stderr.trim()));
        }
        return vec![];
    }
    let pools = host
        .run(&["zpool", "status", "-j", "--json-int", "-p", "-P"])
        .filter(|o| o.ok)
        .and_then(|o| parse_status_json(&o.stdout))
        .unwrap_or_else(|| {
            let text = host
                .run(&["zpool", "status", "-P"])
                .map(|o| o.stdout)
                .unwrap_or_default();
            parse_status(&text)
        });
    let datasets = host
        .run(&[
            "zfs",
            "list",
            "-Hp",
            "-t",
            "filesystem,volume",
            "-o",
            "name,type,used,avail,volsize,mountpoint",
        ])
        .map(|o| parse_datasets(&o.stdout))
        .unwrap_or_default();

    let mut out = vec![];
    for line in list.stdout.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 4 {
            continue;
        }
        let name = f[0].to_string();
        let st = pools.iter().find(|p| p.name == name);
        let health = pool_health(f[3]);
        let mut problems = vec![];
        if health != Health::Ok {
            problems.push(format!("pool is {}", f[3].to_lowercase()));
        }
        let mut disks = vec![];
        let mut layout = String::new();
        if let Some(st) = st {
            disks = st
                .nodes
                .iter()
                .map(|n| to_disk_node(n, block, &mut problems))
                .collect();
            layout = layout_of(&st.nodes);
        }
        let mine: Vec<&Dataset> = datasets
            .iter()
            .filter(|d| d.name == name || d.name.starts_with(&format!("{name}/")))
            .collect();
        let root = mine.iter().find(|d| d.name == name);
        let (size, used) = match root {
            Some(r) => (Some(r.used + r.avail), Some(r.used)),
            None => (f[1].parse().ok(), f[2].parse().ok()),
        };
        let volumes = mine
            .iter()
            .map(|d| Volume {
                name: d.name.clone(),
                kind: if d.typ == "volume" {
                    "zvol".into()
                } else {
                    "dataset".into()
                },
                mountpoint: d.mountpoint.clone(),
                used: Some(d.used),
                size: d.volsize,
                fs: Some(if d.typ == "volume" {
                    zvol_fs(host, block, &d.name)
                } else {
                    "zfs".into()
                }),
                note: None,
            })
            .collect();
        out.push(Array {
            uuid: None,
            mountpoint: root.and_then(|r| r.mountpoint.clone()),
            device: None,
            name,
            backends: vec![Backend::Zfs],
            layers: vec![],
            layout,
            size,
            used,
            health,
            problems,
            last_scrub: st.and_then(|s| s.last_scrub.clone()),
            last_scrub_time: st.and_then(|s| s.scrub_time),
            scrub_errors: st.and_then(|s| s.scrub_errors),
            last_sync_time: None,
            fragmentation: f.get(4).and_then(|x| x.trim_end_matches('%').parse().ok()),
            disks,
            volumes,
        });
    }
    out
}

/// `zvol`, or `zvol: ext4` when the block device holds a filesystem.
fn zvol_fs(host: &dyn Host, block: &Block, name: &str) -> String {
    host.link(&format!("/dev/zvol/{name}"))
        .and_then(|t| {
            let k = t.rsplit('/').next()?.to_string();
            block.devs.get(&k)?.fstype.clone()
        })
        .map(|f| format!("zvol: {f}"))
        .unwrap_or_else(|| "zvol".into())
}

fn pool_health(s: &str) -> Health {
    match s {
        "ONLINE" => Health::Ok,
        "DEGRADED" => Health::Degraded,
        "FAULTED" | "UNAVAIL" | "SUSPENDED" | "REMOVED" => Health::Faulted,
        _ => Health::Unknown,
    }
}

fn member_health(s: &str) -> Health {
    match s {
        "ONLINE" | "AVAIL" | "INUSE" => Health::Ok,
        "DEGRADED" | "OFFLINE" => Health::Degraded,
        "FAULTED" | "UNAVAIL" | "REMOVED" => Health::Faulted,
        _ => Health::Unknown,
    }
}

#[derive(Debug, Default)]
pub struct PoolStatus {
    pub name: String,
    pub last_scrub: Option<String>,
    pub scrub_time: Option<i64>,
    pub scrub_errors: Option<u64>,
    pub nodes: Vec<Node>,
}

#[derive(Debug, Default, Clone)]
pub struct Node {
    pub name: String,
    pub state: String,
    pub errors: (u64, u64, u64),
    /// Text after the error columns, e.g. `was /dev/sdc1`, `(resilvering)`.
    pub extra: String,
    pub children: Vec<Node>,
}

pub fn parse_status(text: &str) -> Vec<PoolStatus> {
    // First split into pools, collecting the scan text and the config lines.
    struct Raw {
        name: String,
        scan: String,
        lines: Vec<(usize, Node)>,
    }
    let mut raws: Vec<Raw> = vec![];
    let mut key = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if !line.starts_with('\t') {
            if let Some((k, v)) = trimmed.split_once(':') {
                let k = k.trim();
                if matches!(
                    k,
                    "pool"
                        | "state"
                        | "scan"
                        | "config"
                        | "errors"
                        | "status"
                        | "action"
                        | "see"
                        | "remove"
                ) {
                    key = k.to_string();
                    if k == "pool" {
                        raws.push(Raw {
                            name: v.trim().to_string(),
                            scan: String::new(),
                            lines: vec![],
                        });
                    } else if k == "scan" {
                        if let Some(r) = raws.last_mut() {
                            r.scan = v.trim().to_string();
                        }
                    }
                    continue;
                }
            }
        }
        let Some(r) = raws.last_mut() else { continue };
        if trimmed.is_empty() {
            continue;
        }
        if key == "scan" {
            r.scan.push(' ');
            r.scan.push_str(trimmed);
            continue;
        }
        if key != "config" || !line.starts_with('\t') {
            continue;
        }
        let body = &line[1..];
        let indent = body.len() - body.trim_start().len();
        let f: Vec<&str> = trimmed.split_whitespace().collect();
        if f[0] == "NAME" {
            continue;
        }
        let num = |i: usize| f.get(i).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
        let has_errs = f.len() >= 5 && f[2].parse::<u64>().is_ok();
        r.lines.push((
            indent,
            Node {
                name: f[0].to_string(),
                state: f.get(1).map(|s| s.to_string()).unwrap_or_default(),
                errors: if has_errs {
                    (num(2), num(3), num(4))
                } else {
                    (0, 0, 0)
                },
                extra: f
                    .iter()
                    .skip(if has_errs { 5 } else { 2 })
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                children: vec![],
            },
        ));
    }

    raws.into_iter()
        .map(|r| {
            let roots = build_tree(r.lines);
            // The pool's own line is a root whose children are the vdevs; the other
            // roots are classes (logs, cache, spares, special, dedup).
            let mut nodes = vec![];
            for n in roots {
                if n.name == r.name {
                    nodes.extend(n.children);
                } else {
                    nodes.push(n);
                }
            }
            let (scrub_time, scrub_errors) = scrub_result(&r.scan);
            PoolStatus {
                last_scrub: scrub_summary(&r.scan),
                scrub_time,
                scrub_errors,
                name: r.name,
                nodes,
            }
        })
        .collect()
}

/// `zpool status -j --json-int -p -P` (OpenZFS 2.3+) into the same shape as the text
/// parser gives. `None` if it isn't that JSON.
pub fn parse_status_json(json: &str) -> Option<Vec<PoolStatus>> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(json).ok()?;
    let pools = v.get("pools")?.as_object()?;
    // Numbers are ints with --json-int; accept strings too.
    fn num(v: Option<&Value>) -> u64 {
        match v {
            Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
            Some(Value::String(s)) => s.parse().unwrap_or(0),
            _ => 0,
        }
    }
    fn node(v: &Value, resilvering: bool) -> Node {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let leaf = matches!(s("vdev_type").as_str(), "disk" | "file");
        let children: Vec<Node> = v
            .get("vdevs")
            .and_then(Value::as_object)
            .map(|m| m.values().map(|c| node(c, resilvering)).collect())
            .unwrap_or_default();
        let mut extra = vec![];
        if !s("was").is_empty() {
            extra.push(format!("was {}", s("was")));
        }
        if leaf && resilvering && num(v.get("scan_processed")) > 0 {
            extra.push("(resilvering)".into());
        }
        Node {
            // Leaves by their full path, as `zpool status -P` prints them.
            name: if leaf && !s("path").is_empty() && s("was").is_empty() {
                s("path")
            } else {
                s("name")
            },
            state: s("state"),
            errors: (
                num(v.get("read_errors")),
                num(v.get("write_errors")),
                num(v.get("checksum_errors")),
            ),
            extra: extra.join(" "),
            children,
        }
    }
    let mut out = vec![];
    for (name, p) in pools {
        let scan = p.get("scan_stats");
        let sget = |k: &str| {
            scan.and_then(|x| x.get(k))
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        let resilvering = sget("function") == "RESILVER" && sget("state") == "SCANNING";
        let mut nodes = vec![];
        if let Some(root) = p
            .get("vdevs")
            .and_then(Value::as_object)
            .and_then(|m| m.get(name).or_else(|| m.values().next()))
        {
            nodes.extend(node(root, resilvering).children);
        }
        // Classes, named as in the text output.
        for (key, class) in [
            ("dedup", "dedup"),
            ("special", "special"),
            ("logs", "logs"),
            ("l2cache", "cache"),
            ("spares", "spares"),
        ] {
            if let Some(m) = p.get(key).and_then(Value::as_object) {
                nodes.push(Node {
                    name: class.into(),
                    children: m.values().map(|c| node(c, resilvering)).collect(),
                    ..Default::default()
                });
            }
        }
        let (mut last_scrub, mut scrub_time, mut scrub_errors) = (None, None, None);
        if sget("function") == "SCRUB" {
            match sget("state") {
                "FINISHED" => {
                    let end = num(scan.and_then(|x| x.get("end_time"))) as i64;
                    let errs = num(scan.and_then(|x| x.get("errors")));
                    scrub_time = (end > 0).then_some(end);
                    scrub_errors = Some(errs);
                    let (y, mo, d, h, mi, _) = crate::timeutil::civil(end);
                    last_scrub = Some(format!(
                        "{y}-{mo:02}-{d:02} {h:02}:{mi:02} UTC ({errs} errors)"
                    ));
                }
                "SCANNING" => last_scrub = Some("in progress".into()),
                "CANCELED" => last_scrub = Some("canceled".into()),
                _ => {}
            }
        }
        out.push(PoolStatus {
            name: name.clone(),
            last_scrub,
            scrub_time,
            scrub_errors,
            nodes,
        });
    }
    Some(out)
}

/// Turn (indent, node) lines into a tree: deeper indent = child of the line above.
fn build_tree(lines: Vec<(usize, Node)>) -> Vec<Node> {
    let mut roots: Vec<Node> = vec![];
    let mut stack: Vec<(usize, Node)> = vec![];
    fn pop(stack: &mut Vec<(usize, Node)>, roots: &mut Vec<Node>) {
        let (_, n) = stack.pop().unwrap();
        match stack.last_mut() {
            Some((_, p)) => p.children.push(n),
            None => roots.push(n),
        }
    }
    for (indent, node) in lines {
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            pop(&mut stack, &mut roots);
        }
        stack.push((indent, node));
    }
    while !stack.is_empty() {
        pop(&mut stack, &mut roots);
    }
    roots
}

/// Finish time and error count of the last completed scrub.
fn scrub_result(scan: &str) -> (Option<i64>, Option<u64>) {
    let Some(rest) = scan.trim().strip_prefix("scrub repaired") else {
        return (None, None);
    };
    let errs = rest
        .split(" with ")
        .nth(1)
        .and_then(|r| r.split(" errors").next())
        .and_then(|e| e.trim().parse().ok());
    let when = rest
        .rsplit(" on ")
        .next()
        .and_then(crate::timeutil::parse_ctime);
    (when, errs)
}

fn scrub_summary(scan: &str) -> Option<String> {
    let s = scan.trim();
    if s.is_empty() || s.starts_with("none") {
        return None;
    }
    if s.starts_with("scrub in progress") {
        return Some("in progress".into());
    }
    if let Some(rest) = s.strip_prefix("scrub repaired") {
        let errs = rest
            .split(" with ")
            .nth(1)
            .and_then(|r| r.split(" errors").next())
            .unwrap_or("?");
        let when = rest
            .split(" on ")
            .last()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return Some(format!("{when} ({errs} errors)"));
    }
    if s.starts_with("scrub canceled") {
        return Some("canceled".into());
    }
    None
}

fn to_disk_node(n: &Node, block: &Block, problems: &mut Vec<String>) -> DiskNode {
    if !n.children.is_empty() || is_class(&n.name) {
        return DiskNode::Group {
            name: n.name.clone(),
            state: if n.state.is_empty() {
                None
            } else {
                Some(n.state.to_lowercase())
            },
            children: n
                .children
                .iter()
                .map(|c| to_disk_node(c, block, problems))
                .collect(),
        };
    }
    // A missing device shows as its GUID with "was /dev/..." after it.
    let path = n
        .extra
        .strip_prefix("was ")
        .map(|s| s.to_string())
        .unwrap_or_else(|| n.name.clone());
    let device = resolve_path(block, &path);
    let disk = device.as_deref().and_then(|d| block.disk_of(d));
    let label = disk.clone().unwrap_or_else(|| short(&path));
    let health = member_health(&n.state);
    if health != Health::Ok {
        problems.push(format!("{label} is {}", n.state.to_lowercase()));
    }
    let (r, w, c) = n.errors;
    if r + w + c > 0 {
        problems.push(format!("{label}: {r} read, {w} write, {c} checksum errors"));
    }
    if n.extra.contains("resilvering") {
        problems.push(format!("{label} resilvering"));
    }
    DiskNode::Member(Member {
        model: None,
        serial: None,
        by_id: None,
        name: path,
        size: device
            .as_deref()
            .and_then(|d| block.devs.get(d))
            .map(|d| d.size),
        disk,
        device,
        state: n.state.to_lowercase(),
        health,
    })
}

fn resolve_path(block: &Block, path: &str) -> Option<String> {
    // zpool -P prints full paths; resolve without touching the host again where possible.
    let rest = path.strip_prefix("/dev/")?;
    if let Some(n) = rest.strip_prefix("disk/by-id/") {
        return block.by_id.get(n).cloned();
    }
    if block.devs.contains_key(rest) {
        return Some(rest.to_string());
    }
    None
}

fn short(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn is_class(name: &str) -> bool {
    matches!(name, "logs" | "cache" | "spares" | "special" | "dedup")
}

fn layout_of(nodes: &[Node]) -> String {
    let data: Vec<&Node> = nodes.iter().filter(|n| !is_class(&n.name)).collect();
    let count_leaves = |n: &Node| -> usize {
        fn c(n: &Node) -> usize {
            if n.children.is_empty() {
                1
            } else {
                n.children.iter().map(c).sum()
            }
        }
        c(n)
    };
    let disks: usize = data.iter().map(|n| count_leaves(n)).sum();
    let groups: Vec<String> = data
        .iter()
        .filter(|n| !n.children.is_empty())
        .map(|n| {
            n.name
                .rsplit_once('-')
                .map(|(t, _)| t.to_string())
                .unwrap_or(n.name.clone())
        })
        .collect();
    let mut s = if groups.is_empty() {
        "stripe".to_string()
    } else if groups.len() == 1 {
        groups[0].clone()
    } else if groups.iter().all(|g| g == &groups[0]) {
        format!("{} x {}", groups.len(), groups[0])
    } else {
        "mixed".to_string()
    };
    s.push_str(&format!(
        ", {disks} disk{}",
        if disks == 1 { "" } else { "s" }
    ));
    for n in nodes.iter().filter(|n| is_class(&n.name)) {
        let k = n.children.len();
        let word = match n.name.as_str() {
            "spares" => "spare",
            "logs" => "log",
            "cache" => "cache",
            other => other,
        };
        s.push_str(&format!(
            ", {k} {word}{}",
            if k == 1 || word == "cache" { "" } else { "s" }
        ));
    }
    s
}

struct Dataset {
    name: String,
    typ: String,
    used: u64,
    avail: u64,
    volsize: Option<u64>,
    mountpoint: Option<String>,
}

fn parse_datasets(text: &str) -> Vec<Dataset> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 6 {
                return None;
            }
            Some(Dataset {
                name: f[0].into(),
                typ: f[1].into(),
                used: f[2].parse().unwrap_or(0),
                avail: f[3].parse().unwrap_or(0),
                volsize: f[4].parse().ok(),
                mountpoint: match f[5] {
                    "-" | "none" | "legacy" | "" => None,
                    m => Some(m.to_string()),
                },
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same pool as JSON (`zpool status -j --json-int -p -P`, OpenZFS 2.3) and as
    /// text (`zpool status -P`) must give the same tree.
    #[test]
    fn status_json_matches_text() {
        let text = "  pool: tank
 state: DEGRADED
  scan: scrub repaired 0B in 05:12:44 with 2 errors on Sun Dec  8 05:36:45 2026
config:

\tNAME                       STATE     READ WRITE CKSUM
\ttank                       DEGRADED     0     0     0
\t  raidz1-0                 DEGRADED     0     0     0
\t    /dev/disk/by-id/b-part1  ONLINE       0     0     0
\t    /dev/disk/by-id/a-part1  ONLINE       3     0     1
\t    1234567890             UNAVAIL      0     0     0  was /dev/sdc1
\tlogs
\t  /dev/nvme0n1p1           ONLINE       0     0     0
\tspares
\t  /dev/sdg1                AVAIL

errors: No known data errors
";
        let json = r#"{"output_version":{"command":"zpool status","vers_major":0,"vers_minor":1},
 "pools":{"tank":{"name":"tank","state":"DEGRADED","guid":1,"txg":5,"spa_version":5000,"zpl_version":5,
  "vdevs":{"tank":{"name":"tank","vdev_type":"root","state":"DEGRADED","read_errors":0,"write_errors":0,"checksum_errors":0,
   "vdevs":{"raidz1-0":{"name":"raidz1-0","vdev_type":"raidz","state":"DEGRADED","read_errors":0,"write_errors":0,"checksum_errors":0,
    "vdevs":{
     "b-part1":{"name":"b-part1","vdev_type":"disk","path":"/dev/disk/by-id/b-part1","state":"ONLINE","read_errors":0,"write_errors":0,"checksum_errors":0},
     "a-part1":{"name":"a-part1","vdev_type":"disk","path":"/dev/disk/by-id/a-part1","state":"ONLINE","read_errors":3,"write_errors":0,"checksum_errors":1},
     "1234567890":{"name":"1234567890","vdev_type":"disk","path":"/dev/sdc1","state":"UNAVAIL","was":"/dev/sdc1","read_errors":0,"write_errors":0,"checksum_errors":0}}}}}},
  "logs":{"/dev/nvme0n1p1":{"name":"/dev/nvme0n1p1","vdev_type":"disk","path":"/dev/nvme0n1p1","state":"ONLINE","read_errors":0,"write_errors":0,"checksum_errors":0}},
  "spares":{"/dev/sdg1":{"name":"/dev/sdg1","vdev_type":"disk","path":"/dev/sdg1","state":"AVAIL"}},
  "scan_stats":{"function":"SCRUB","state":"FINISHED","start_time":1796693841,"end_time":1796708205,"errors":2},
  "error_count":0}}}"#;
        let a = &parse_status(text)[0];
        let b = &parse_status_json(json).unwrap()[0];
        let shape = |p: &PoolStatus| format!("{:?}", p.nodes);
        assert_eq!(shape(a), shape(b));
        assert_eq!(layout_of(&a.nodes), layout_of(&b.nodes));
        assert_eq!(a.scrub_errors, b.scrub_errors);
        assert_eq!(b.scrub_time, Some(1796708205));
        assert_eq!(
            b.last_scrub.as_deref(),
            Some("2026-12-08 05:36 UTC (2 errors)")
        );
        assert!(parse_status_json("pool: tank").is_none());
    }

    const STATUS: &str = "  pool: tank
 state: DEGRADED
status: One or more devices could not be used because the label is missing or
\tinvalid.  Sufficient replicas exist for the pool to continue
\tfunctioning in a degraded state.
action: Replace the device using 'zpool replace'.
   see: https://openzfs.github.io/openzfs-docs/msg/ZFS-8000-4J
  scan: scrub repaired 0B in 00:10:02 with 0 errors on Sun Dec  8 00:34:03 2026
config:

\tNAME                                      STATE     READ WRITE CKSUM
\ttank                                      DEGRADED     0     0     0
\t  raidz1-0                                DEGRADED     0     0     0
\t    /dev/disk/by-id/ata-WDC_A-part1       ONLINE       0     0     0
\t    /dev/disk/by-id/ata-WDC_B-part1       ONLINE       0     0     2
\t    1234567890123456789                   UNAVAIL      0     0     0  was /dev/disk/by-id/ata-WDC_C-part1
\tspares
\t  /dev/disk/by-id/ata-WDC_D-part1         AVAIL

errors: No known data errors

  pool: fast
 state: ONLINE
  scan: none requested
config:

\tNAME            STATE     READ WRITE CKSUM
\tfast            ONLINE       0     0     0
\t  mirror-0      ONLINE       0     0     0
\t    /dev/sdx    ONLINE       0     0     0
\t    /dev/sdy    ONLINE       0     0     0
\t  mirror-1      ONLINE       0     0     0
\t    /dev/sdz    ONLINE       0     0     0
\t    /dev/sdw    ONLINE       0     0     0

errors: No known data errors
";

    #[test]
    fn parses_two_pools() {
        let p = parse_status(STATUS);
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "tank");
        assert_eq!(
            p[0].last_scrub.as_deref(),
            Some("Sun Dec 8 00:34:03 2026 (0 errors)")
        );
        assert_eq!(p[0].nodes.len(), 2);
        assert_eq!(p[0].nodes[0].name, "raidz1-0");
        assert_eq!(p[0].nodes[0].children.len(), 3);
        assert_eq!(p[0].nodes[0].children[1].errors, (0, 0, 2));
        assert_eq!(
            p[0].nodes[0].children[2].extra,
            "was /dev/disk/by-id/ata-WDC_C-part1"
        );
        assert_eq!(p[0].nodes[1].name, "spares");
        assert_eq!(p[0].nodes[1].children[0].state, "AVAIL");
        assert_eq!(layout_of(&p[0].nodes), "raidz1, 3 disks, 1 spare");
        assert_eq!(p[1].last_scrub, None);
        assert_eq!(layout_of(&p[1].nodes), "2 x mirror, 4 disks");
    }

    #[test]
    fn stripe_layout() {
        let p = parse_status(
            "  pool: s\n state: ONLINE\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ts ONLINE 0 0 0\n\t  /dev/sda ONLINE 0 0 0\n\t  /dev/sdb ONLINE 0 0 0\n",
        );
        assert_eq!(layout_of(&p[0].nodes), "stripe, 2 disks");
    }
}
