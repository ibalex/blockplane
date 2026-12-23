//! Block devices: lsblk for the list, sysfs for how they stack, /dev/disk/by-* for
//! stable names, /proc/mounts for what is mounted where.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

use crate::host::Host;

#[derive(Debug, Clone, Default)]
pub struct Dev {
    pub kname: String,
    /// lsblk NAME: the mapper name for dm devices (`vg0-root`), else the kernel name.
    pub name: String,
    /// `disk`, `part`, `raid1`, `raid5`, `crypt`, `lvm`, `loop`, `rom`, ...
    pub typ: String,
    pub size: u64,
    pub fstype: Option<String>,
    pub uuid: Option<String>,
    pub label: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub vendor: Option<String>,
    pub wwn: Option<String>,
    /// Firmware revision.
    pub rev: Option<String>,
    pub rota: bool,
    pub tran: Option<String>,
    /// Devices this one is built on (partition -> disk, md -> members, dm -> slaves).
    pub parents: Vec<String>,
    /// Devices built on this one.
    pub children: Vec<String>,
}

impl Dev {
    pub fn is_disk(&self) -> bool {
        self.typ == "disk" && !self.kname.starts_with("zram") && !self.kname.starts_with("zd")
    }
    pub fn is_part(&self) -> bool {
        self.typ == "part"
    }
}

#[derive(Debug, Clone, Default)]
pub struct Mount {
    pub source: String,
    pub target: String,
    pub fstype: String,
    pub options: String,
    /// Resolved block device, if the source is one.
    pub dev: Option<String>,
}

impl Mount {
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options
            .split(',')
            .find_map(|o| o.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
    }
}

#[derive(Debug, Default)]
pub struct Block {
    pub devs: BTreeMap<String, Dev>,
    /// `/dev/disk/by-id` link name -> kernel name.
    pub by_id: HashMap<String, String>,
    pub mounts: Vec<Mount>,
}

const LSBLK: &[&str] = &[
    "lsblk",
    "-J",
    "-b",
    "-l",
    "-o",
    "NAME,KNAME,PKNAME,TYPE,SIZE,FSTYPE,UUID,LABEL,VENDOR,MODEL,SERIAL,WWN,REV,ROTA,TRAN",
];

impl Block {
    pub fn read(host: &dyn Host, notes: &mut Vec<String>) -> Block {
        let mut b = Block::default();
        match host.run(LSBLK) {
            Some(o) if o.ok => b.parse_lsblk(&o.stdout),
            Some(o) => notes.push(format!("lsblk failed: {}", o.stderr.trim())),
            None => notes.push("lsblk not found (util-linux); no disks listed".into()),
        }
        b.read_stacking(host);
        b.read_links(host);
        if let Some(m) = host.read("/proc/mounts") {
            b.mounts = parse_mounts(&m);
            let resolved: Vec<Option<String>> = b
                .mounts
                .iter()
                .map(|m| b.resolve(host, &m.source))
                .collect();
            for (m, d) in b.mounts.iter_mut().zip(resolved) {
                m.dev = d;
            }
            // Without udev data (containers) lsblk has no FSTYPE; take it from mounts.
            for m in &b.mounts {
                if let Some(d) = m.dev.as_ref().and_then(|k| b.devs.get_mut(k)) {
                    d.fstype.get_or_insert_with(|| m.fstype.clone());
                }
            }
        }
        b
    }

    fn parse_lsblk(&mut self, json: &str) {
        let Ok(v) = serde_json::from_str::<Value>(json) else {
            return;
        };
        let Some(list) = v.get("blockdevices").and_then(|x| x.as_array()) else {
            return;
        };
        for d in list {
            let kname = s(d, "kname").or_else(|| s(d, "name")).unwrap_or_default();
            if kname.is_empty() || self.devs.contains_key(&kname) {
                continue; // list mode repeats devices that have several parents
            }
            let dev = Dev {
                name: s(d, "name").unwrap_or_else(|| kname.clone()),
                typ: s(d, "type").unwrap_or_default(),
                size: num(d.get("size")),
                fstype: s(d, "fstype"),
                uuid: s(d, "uuid"),
                label: s(d, "label"),
                model: s(d, "model").map(|m| m.trim().to_string()),
                serial: s(d, "serial").map(|m| m.trim().to_string()),
                vendor: s(d, "vendor")
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty()),
                wwn: s(d, "wwn"),
                rev: s(d, "rev").map(|m| m.trim().to_string()),
                rota: boolish(d.get("rota")),
                tran: s(d, "tran"),
                parents: s(d, "pkname").into_iter().collect(),
                kname: kname.clone(),
                children: vec![],
            };
            self.devs.insert(kname, dev);
        }
    }

    /// md and dm devices list their members in /sys/block/X/slaves.
    fn read_stacking(&mut self, host: &dyn Host) {
        let names: Vec<String> = self.devs.keys().cloned().collect();
        for k in &names {
            let slaves = host.list(&format!("/sys/block/{k}/slaves"));
            if !slaves.is_empty() {
                self.devs.get_mut(k).unwrap().parents = slaves;
            }
        }
        for k in &names {
            for p in self.devs[k].parents.clone() {
                if let Some(pd) = self.devs.get_mut(&p) {
                    if !pd.children.contains(k) {
                        pd.children.push(k.clone());
                    }
                }
            }
        }
    }

    fn read_links(&mut self, host: &dyn Host) {
        for name in host.list("/dev/disk/by-id") {
            if let Some(t) = host.link(&format!("/dev/disk/by-id/{name}")) {
                self.by_id.insert(name, last(&t));
            }
        }
    }

    /// Best stable by-id path for a device, preferring names with model and serial.
    pub fn best_by_id(&self, kname: &str) -> Option<String> {
        let mut c: Vec<&String> = self
            .by_id
            .iter()
            .filter(|(_, k)| *k == kname)
            .map(|(n, _)| n)
            .collect();
        let rank = |n: &str| -> u8 {
            if n.starts_with("wwn-") || n.starts_with("nvme-eui.") || n.starts_with("nvme-nvme.") {
                2
            } else if n.contains("_1") && n.starts_with("nvme-") {
                1 // nvme-Model_Serial_1 namespace aliases
            } else {
                0
            }
        };
        c.sort_by(|a, b| {
            rank(a)
                .cmp(&rank(b))
                .then(a.len().cmp(&b.len()))
                .then(a.cmp(b))
        });
        c.first().map(|n| format!("/dev/disk/by-id/{n}"))
    }

    /// Turn a device path (`/dev/sda1`, `/dev/mapper/x`, `/dev/disk/by-id/...`,
    /// `/dev/md/name`) into a kernel name.
    pub fn resolve(&self, host: &dyn Host, path: &str) -> Option<String> {
        let rest = path.strip_prefix("/dev/")?;
        if let Some(n) = rest.strip_prefix("mapper/") {
            return self
                .devs
                .values()
                .find(|d| d.name == n)
                .map(|d| d.kname.clone());
        }
        if let Some(n) = rest.strip_prefix("disk/by-id/") {
            return self.by_id.get(n).cloned();
        }
        if rest.starts_with("disk/") || rest.starts_with("md/") {
            return host.link(path).map(|t| last(&t));
        }
        if self.devs.contains_key(rest) {
            return Some(rest.to_string());
        }
        // /dev/vg/lv style
        if let Some((vg, lv)) = rest.split_once('/') {
            let n = format!("{}-{}", vg.replace('-', "--"), lv.replace('-', "--"));
            return self
                .devs
                .values()
                .find(|d| d.name == n)
                .map(|d| d.kname.clone());
        }
        None
    }

    /// The whole disks a device is built on, following partitions, md and dm down.
    pub fn disks_under(&self, kname: &str) -> Vec<String> {
        let mut out = vec![];
        let mut stack = vec![kname.to_string()];
        while let Some(k) = stack.pop() {
            let Some(d) = self.devs.get(&k) else { continue };
            if d.is_disk() {
                if !out.contains(&k) {
                    out.push(k);
                }
            } else {
                stack.extend(d.parents.iter().cloned());
            }
        }
        out.sort();
        out
    }

    /// The whole disk a partition (or the disk itself) belongs to.
    pub fn disk_of(&self, kname: &str) -> Option<String> {
        let d = self.devs.get(kname)?;
        if d.is_disk() {
            return Some(kname.to_string());
        }
        if d.is_part() {
            return d.parents.first().cloned();
        }
        None
    }

    pub fn mounts_of(&self, kname: &str) -> Vec<&Mount> {
        self.mounts
            .iter()
            .filter(|m| m.dev.as_deref() == Some(kname))
            .collect()
    }

    /// Main mount point of a device: the shortest one (`/srv/data` before
    /// `/srv/data/.snapshots`).
    pub fn mountpoint(&self, kname: &str) -> Option<String> {
        self.mounts_of(kname)
            .iter()
            .map(|m| m.target.clone())
            .min_by_key(|t| t.len())
    }

    /// The mount whose target contains `path` (longest match).
    pub fn mount_for_path(&self, path: &str) -> Option<&Mount> {
        let p = path.trim_end_matches('/');
        self.mounts
            .iter()
            .filter(|m| {
                let t = m.target.trim_end_matches('/');
                t.is_empty() || p == t || p.starts_with(&format!("{t}/"))
            })
            .max_by_key(|m| m.target.len())
    }
}

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn num(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(x)) => x.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn boolish(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(x)) => x == "1" || x == "true",
        Some(Value::Number(n)) => n.as_u64() == Some(1),
        _ => false,
    }
}

fn last(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// /proc/mounts escapes space, tab, newline and backslash as octal.
pub fn unescape(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() {
            if let Ok(n) = u8::from_str_radix(&s[i + 1..i + 4], 8) {
                out.push(n);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some(Mount {
                source: unescape(f.next()?),
                target: unescape(f.next()?),
                fstype: f.next()?.to_string(),
                options: f.next().unwrap_or("").to_string(),
                dev: None,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_unescape_spaces() {
        let m = parse_mounts("/dev/sdb1 /mnt/my\\040disk xfs rw,relatime 0 0\n");
        assert_eq!(m[0].target, "/mnt/my disk");
        assert_eq!(m[0].option("relatime"), None);
    }

    #[test]
    fn mount_options() {
        let m = parse_mounts("/dev/md0 /srv/data btrfs rw,subvolid=256,subvol=/@data 0 0\n");
        assert_eq!(m[0].option("subvol"), Some("/@data"));
    }
}
