//! `bp check`: read-only health report with monitoring-plugin exit codes.

use serde::Serialize;

use crate::host::Host;
use crate::model::{Array, Backend, Health, Inventory};
use crate::smart::{self, Smart};
use crate::timeutil::ago;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Unknown,
    Warning,
    Critical,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Ok => "OK",
            Level::Info => "INFO",
            Level::Unknown => "UNKNOWN",
            Level::Warning => "WARNING",
            Level::Critical => "CRITICAL",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub level: Level,
    /// Array name or disk (`disk sda`).
    pub target: String,
    pub message: String,
}

/// Limits for warnings. Fixed for now; the config file (milestone 6) will set them.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub usage_warning: u64,
    pub usage_critical: u64,
    pub scrub_max_days: i64,
    pub sync_max_days: i64,
    pub long_test_max_days: u64,
    pub temp_warning: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            usage_warning: 80,
            usage_critical: 90,
            scrub_max_days: 35,
            sync_max_days: 2,
            long_test_max_days: 60,
            temp_warning: 55,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// Worst level among the findings (info doesn't count).
    pub status: Level,
    /// The exit code: 0 ok, 1 warning, 2 critical, 3 unknown.
    pub exit: u8,
    pub findings: Vec<Finding>,
    /// Arrays and disks with nothing worse than info.
    pub ok: Vec<String>,
}

pub fn run(
    host: &dyn Host,
    inv: &Inventory,
    arrays: &[&Array],
    // Disks named on the command line, checked besides the arrays' members.
    disks: &[String],
    all_disks: bool,
    lim: Limits,
    now: i64,
) -> Report {
    let mut findings = vec![];
    let mut ok = vec![];
    for a in arrays {
        let f = check_array(host, a, lim, now);
        if f.iter().all(|x| x.level <= Level::Info) {
            ok.push(a.name.clone());
        }
        findings.extend(f);
    }
    let disk_names: Vec<String> = if all_disks {
        inv.disks.iter().map(|d| d.name.clone()).collect()
    } else {
        let mut v: Vec<String> = arrays.iter().flat_map(|a| member_disks(a)).collect();
        v.extend(disks.iter().cloned());
        v.sort();
        v.dedup();
        v
    };
    if !disk_names.is_empty() && !host.has("smartctl") {
        findings.push(Finding {
            level: Level::Info,
            target: "disks".into(),
            message: format!(
                "SMART not checked: {}",
                crate::doctor::hint(host, "smartctl")
            ),
        });
    }
    for name in disk_names.iter().filter(|_| host.has("smartctl")) {
        let sm = smart::read(host, name);
        // A disk no array or mount uses: say so, so it is clear it was checked too.
        let unused = inv.disks.iter().any(|d| d.name == *name && d.is_free());
        let label = if unused {
            format!("{name} (unused)")
        } else {
            name.clone()
        };
        let f = check_disk(&label, &sm, lim);
        if sm.unavailable.is_none() && f.iter().all(|x| x.level <= Level::Info) {
            ok.push(format!("disk {label}"));
        }
        findings.extend(f);
    }
    findings.sort_by_key(|f| std::cmp::Reverse(f.level));
    let status = findings
        .iter()
        .map(|f| f.level)
        .filter(|l| *l != Level::Info)
        .max()
        .unwrap_or(Level::Ok);
    // Nagios precedence: critical > warning > unknown.
    let exit = if findings.iter().any(|f| f.level == Level::Critical) {
        2
    } else if findings.iter().any(|f| f.level == Level::Warning) {
        1
    } else if findings.iter().any(|f| f.level == Level::Unknown) {
        3
    } else {
        0
    };
    Report {
        status,
        exit,
        findings,
        ok,
    }
}

fn member_disks(a: &Array) -> Vec<String> {
    fn walk(n: &crate::model::DiskNode, out: &mut Vec<String>) {
        match n {
            crate::model::DiskNode::Group { children, .. } => {
                children.iter().for_each(|c| walk(c, out))
            }
            crate::model::DiskNode::Member(m) => out.extend(m.disk.clone()),
        }
    }
    let mut out = vec![];
    a.disks.iter().for_each(|n| walk(n, &mut out));
    out
}

pub fn check_array(host: &dyn Host, a: &Array, lim: Limits, now: i64) -> Vec<Finding> {
    let mut f = vec![];
    let mut add = |level: Level, message: String| {
        f.push(Finding {
            level,
            target: a.name.clone(),
            message,
        })
    };

    let level = match a.health {
        Health::Faulted | Health::Degraded => Level::Critical,
        Health::Unknown => Level::Unknown,
        Health::Ok => Level::Warning, // problems on a healthy array (errors, mismatches)
    };
    for p in &a.problems {
        add(level, p.clone());
    }
    if a.problems.is_empty() && a.health != Health::Ok {
        let why = if a.backends.contains(&Backend::Lvm) {
            "health unknown: LVM checks need root (vgs); run bp as root or allow sudo".to_string()
        } else {
            format!("array is {}", a.health.as_str())
        };
        add(level, why);
    }

    if let (Some(used), Some(size)) = (a.used, a.size) {
        if size > 0 && !a.backends.contains(&Backend::Lvm) {
            let pct = used * 100 / size;
            if pct >= lim.usage_critical {
                add(
                    Level::Critical,
                    format!("{pct}% full (limit {}%)", lim.usage_critical),
                );
            } else if pct >= lim.usage_warning {
                add(
                    Level::Warning,
                    format!("{pct}% full (limit {}%)", lim.usage_warning),
                );
            }
            if let Some(frag) = a.fragmentation {
                if frag >= 50 && pct >= lim.usage_warning {
                    add(
                        Level::Warning,
                        format!(
                            "{frag}% free-space fragmentation on a {pct}% full pool: writes will slow down"
                        ),
                    );
                } else if frag >= 50 {
                    add(
                        Level::Info,
                        format!("{frag}% free-space fragmentation (fine while the pool has room)"),
                    );
                }
            }
        }
    }

    if a.backends == [Backend::Zfs] {
        match (a.scrub_errors, a.last_scrub_time) {
            (Some(e), _) if e > 0 => add(Level::Critical, format!("last scrub found {e} errors")),
            _ => {}
        }
        match a.last_scrub_time {
            Some(t) if now - t > lim.scrub_max_days * 86400 => add(
                Level::Warning,
                format!(
                    "last scrub {} (limit {} days)",
                    ago(now - t),
                    lim.scrub_max_days
                ),
            ),
            None if a.last_scrub.as_deref() != Some("in progress") => {
                add(Level::Warning, "never scrubbed".into())
            }
            _ => {}
        }
    }

    // md and Btrfs don't remember scrubs; bp scrub records them in the history file.
    if a.backends == [Backend::Mdadm] || a.backends == [Backend::Btrfs] {
        let rec = crate::ops::scrub::recorded(host);
        match crate::ops::scrub::last_scrub(a, &rec) {
            // md's mismatch count is already reported from the array itself.
            (_, Some(e)) if e > 0 && a.backends == [Backend::Btrfs] => {
                add(Level::Warning, format!("last scrub found {e} errors"))
            }
            (Some(t), _) if now - t > lim.scrub_max_days * 86400 => add(
                Level::Warning,
                format!(
                    "last scrub {} (limit {} days)",
                    ago(now - t),
                    lim.scrub_max_days
                ),
            ),
            (None, _) if !a.layout.starts_with("raid0") && !a.layout.starts_with("linear") => add(
                Level::Info,
                format!("no scrub recorded by bp yet (bp scrub {})", a.name),
            ),
            _ => {}
        }
    }

    if a.backends.contains(&Backend::Mergerfs) {
        if let Some(msg) = a
            .mountpoint
            .as_deref()
            .and_then(|mp| mergerfs_full(host, mp))
        {
            add(Level::Warning, msg);
        }
    }

    if a.backends.contains(&Backend::Snapraid) {
        match a.last_sync_time {
            Some(t) if now - t > lim.sync_max_days * 86400 => add(
                Level::Warning,
                format!(
                    "last snapraid sync {} (limit {} days)",
                    ago(now - t),
                    lim.sync_max_days
                ),
            ),
            Some(_) => {}
            None => add(
                Level::Warning,
                "no snapraid sync yet (content files missing): run bp snapraid sync to protect it"
                    .into(),
            ),
        }
    }

    if a.backends == [Backend::Btrfs] || a.layers.first().is_some_and(|l| l == "btrfs") {
        if let Some(mp) = &a.mountpoint {
            for (level, msg) in btrfs_device_stats(host, mp) {
                add(level, msg);
            }
        }
    }
    f
}

/// The non-zero counters from `btrfs --format json device stats`.
fn device_stats_json(json: &str) -> Option<Vec<(Level, String)>> {
    use serde_json::Value;
    let v: Value = serde_json::from_str(json).ok()?;
    let mut out = vec![];
    for d in v.get("device-stats")?.as_array()? {
        let dev = d
            .get("device")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .trim_start_matches("/dev/");
        for (k, n) in d.as_object()? {
            if !k.ends_with("_errs") {
                continue;
            }
            let n = match n {
                Value::Number(x) => x.as_u64().unwrap_or(0),
                Value::String(x) => x.parse().unwrap_or(0),
                _ => 0,
            };
            if n == 0 {
                continue;
            }
            let level = if k.contains("corruption") || k.contains("generation") {
                Level::Critical
            } else {
                Level::Warning
            };
            out.push((level, format!("{dev}: {n} {}", k.replace('_', " "))));
        }
    }
    Some(out)
}

/// `btrfs device stats -c`: non-zero error counters per device. Needs root; skipped
/// quietly when it can't run.
/// A mergerfs pool whose every branch has less free space than its minfreespace:
/// creating a file fails with "No space left on device" although there is room
/// (small disks with mergerfs's 4G default).
fn mergerfs_full(host: &dyn Host, mount: &str) -> Option<String> {
    let fstab = host.read("/etc/fstab")?;
    let line = fstab.lines().find(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        !l.trim_start().starts_with('#')
            && w.len() >= 4
            && w[1].trim_end_matches('/') == mount.trim_end_matches('/')
            && w[2].contains("mergerfs")
    })?;
    let w: Vec<&str> = line.split_whitespace().collect();
    let opt = w[3]
        .split(',')
        .find_map(|o| o.strip_prefix("minfreespace="))
        .unwrap_or("4G");
    let reserve = crate::ops::zfs::parse_size(opt)?;
    let mut free = vec![];
    for b in w[0].split(':') {
        let b = b.split('=').next().unwrap_or(b);
        let o = host
            .run(&["df", "-B1", "--output=avail", b])
            .filter(|o| o.ok)?;
        free.push(o.stdout.lines().nth(1)?.trim().parse::<u64>().ok()?);
    }
    let most = free.iter().copied().max()?;
    (most < reserve).then(|| {
        format!(
            "new files fail with \"No space left on device\": every branch has less free space than minfreespace={opt} (most free: {}); lower it in /etc/fstab (e.g. minfreespace={}M) and remount {mount}",
            crate::render::size(most),
            ((most / 20) >> 20).max(1)
        )
    })
}

fn btrfs_device_stats(host: &dyn Host, mountpoint: &str) -> Vec<(Level, String)> {
    // JSON where btrfs-progs has it (`--format json`, 5.x+), else the text.
    if let Some(found) = host
        .run_root(&["btrfs", "--format", "json", "device", "stats", mountpoint])
        .filter(|o| o.ok)
        .and_then(|o| device_stats_json(&o.stdout))
    {
        return found;
    }
    let Some(o) = host.run_root(&["btrfs", "device", "stats", mountpoint]) else {
        return vec![];
    };
    let mut out = vec![];
    for l in o.stdout.lines() {
        // [/dev/sdb].write_io_errs    0
        let Some((name, n)) = l.rsplit_once(char::is_whitespace) else {
            continue;
        };
        let Ok(n) = n.trim().parse::<u64>() else {
            continue;
        };
        if n == 0 {
            continue;
        }
        let name = name.trim();
        let (dev, counter) = name.split_once("].").unwrap_or((name, ""));
        let dev = dev.trim_start_matches('[').trim_start_matches("/dev/");
        let level = if counter.contains("corruption") || counter.contains("generation") {
            Level::Critical
        } else {
            Level::Warning
        };
        out.push((level, format!("{dev}: {n} {}", counter.replace('_', " "))));
    }
    out
}

pub fn check_disk(name: &str, s: &Smart, lim: Limits) -> Vec<Finding> {
    let mut f = vec![];
    let target = format!("disk {name}");
    let mut add = |level: Level, message: String| {
        f.push(Finding {
            level,
            target: target.clone(),
            message,
        })
    };
    if let Some(why) = &s.unavailable {
        add(Level::Info, format!("SMART unavailable: {why}"));
        return f;
    }
    if s.passed == Some(false) {
        add(
            Level::Critical,
            "SMART overall health check FAILED: replace this disk".into(),
        );
    }
    for (what, v) in [
        ("reallocated sectors", s.reallocated_sectors),
        ("pending sectors", s.pending_sectors),
        ("uncorrectable sectors", s.offline_uncorrectable),
        ("media errors", s.media_errors),
    ] {
        if let Some(n) = v.filter(|n| *n > 0) {
            add(Level::Warning, format!("{n} {what}"));
        }
    }
    if let Some(p) = s.percentage_used.filter(|p| *p >= 90) {
        add(Level::Warning, format!("{p}% of rated wear used"));
    }
    if let Some(t) = s.temperature_c.filter(|t| *t >= lim.temp_warning) {
        add(
            Level::Warning,
            format!("{t}°C (limit {}°C)", lim.temp_warning),
        );
    }
    if let Some(t) = &s.last_test {
        if !t.passed {
            add(
                Level::Critical,
                format!("last {} self-test failed: {}", t.kind, t.status),
            );
        }
    }
    match s.last_long_test_hours_ago {
        Some(h) if h > lim.long_test_max_days * 24 => add(
            Level::Info,
            format!("last long self-test {} days ago", h / 24),
        ),
        None if s.test_running.is_none() => add(
            Level::Info,
            "no long self-test on record (bp disk check --long)".into(),
        ),
        _ => {}
    }
    if let Some(p) = s.test_running {
        add(Level::Info, format!("self-test running, {p}% done"));
    }
    f
}

pub fn render(r: &Report) -> String {
    // The same message on several disks becomes one line: "disk sdb, sdc".
    let mut rows: Vec<(Level, Vec<String>, String)> = vec![];
    for f in &r.findings {
        let disk = f.target.strip_prefix("disk ");
        match rows.iter_mut().find(|(l, t, m)| {
            *l == f.level && m == &f.message && disk.is_some() && t[0].starts_with("disk ")
        }) {
            Some((_, t, _)) => t.push(disk.unwrap().to_string()),
            None => rows.push((f.level, vec![f.target.clone()], f.message.clone())),
        }
    }
    // Long disk lists go after the message so they don't widen the target column.
    let table: Vec<Vec<String>> = rows
        .into_iter()
        .map(|(l, t, m)| {
            let (target, message) = if t.len() > 2 {
                let names: Vec<&str> = t
                    .iter()
                    .map(|x| x.strip_prefix("disk ").unwrap_or(x))
                    .collect();
                (
                    format!("{} disks", t.len()),
                    format!("{m}: {}", names.join(", ")),
                )
            } else {
                (t.join(", "), m)
            };
            vec![l.word().to_string(), target, message]
        })
        .collect();
    let mut out = crate::render::table(&table);
    if !r.ok.is_empty() {
        out.push_str(&format!("OK  {}\n", r.ok.join(", ")));
    }
    if out.is_empty() {
        out.push_str("OK  nothing to check\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn btrfs_stats_json() {
        let j = r#"{"__header":{"version":"1"},"device-stats":[
          {"device":"/dev/sdb","devid":1,"write_io_errs":0,"read_io_errs":2,"flush_io_errs":0,"corruption_errs":"1","generation_errs":0},
          {"device":"/dev/sdc","devid":2,"write_io_errs":0,"read_io_errs":0,"flush_io_errs":0,"corruption_errs":0,"generation_errs":0}]}"#;
        let f = device_stats_json(j).unwrap();
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(f.contains(&(Level::Warning, "sdb: 2 read io errs".into())));
        assert!(f.contains(&(Level::Critical, "sdb: 1 corruption errs".into())));
        assert!(device_stats_json("[/dev/sdb].write_io_errs 0").is_none());
    }

    #[test]
    fn disk_findings() {
        let s = Smart {
            passed: Some(true),
            pending_sectors: Some(8),
            temperature_c: Some(60),
            ..Default::default()
        };
        let f = check_disk("sda", &s, Limits::default());
        assert!(
            f.iter()
                .any(|x| x.level == Level::Warning && x.message == "8 pending sectors")
        );
        assert!(f.iter().any(|x| x.message.starts_with("60°C")));
        let failing = Smart {
            passed: Some(false),
            ..Default::default()
        };
        assert_eq!(
            check_disk("sdb", &failing, Limits::default())[0].level,
            Level::Critical
        );
    }

    #[test]
    fn btrfs_stats() {
        struct H;
        impl Host for H {
            fn run(&self, _: &[&str]) -> Option<crate::host::CmdOut> {
                Some(crate::host::CmdOut {
                    ok: false,
                    stdout: "[/dev/sdb].write_io_errs    3\n[/dev/sdb].corruption_errs   0\n[/dev/sdc].generation_errs 1\n".into(),
                    stderr: String::new(),
                })
            }
            fn read(&self, _: &str) -> Option<String> {
                None
            }
            fn list(&self, _: &str) -> Vec<String> {
                vec![]
            }
            fn link(&self, _: &str) -> Option<String> {
                None
            }
            fn has(&self, _: &str) -> bool {
                true
            }
            fn mtime(&self, _: &str) -> Option<i64> {
                None
            }
        }
        let v = btrfs_device_stats(&H, "/backup");
        assert_eq!(v.len(), 2);
        assert_eq!(v[0], (Level::Warning, "sdb: 3 write io errs".into()));
        assert_eq!(v[1].0, Level::Critical);
    }
}
