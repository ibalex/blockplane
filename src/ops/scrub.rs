//! `bp scrub`: start, follow or stop the backend's own scrub (zpool scrub, an md
//! `check`, btrfs scrub, snapraid scrub), and record it in the history file so
//! `bp check` can report scrub ages for backends that don't remember them (md).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{Value, json};

use super::Ctx;
use crate::model::{Array, Backend, JSON_VERSION};
use crate::plan::Plan;
use crate::timeutil;

#[derive(Args, Debug, Clone)]
#[command(after_help = "Examples:
  bp scrub                     every array: scrub state and last scrub
  bp scrub tank                start a scrub of tank (it runs in the background)
  bp scrub tank --follow       start it and show progress until it finishes
  bp scrub --all --follow      every array that can be scrubbed (what a schedule runs)
  bp scrub tank --stop         stop a running scrub")]
pub struct ScrubArgs {
    /// Arrays to scrub (left out: list every array's scrub state)
    pub arrays: Vec<String>,
    /// Every array that has something to scrub
    #[arg(long, conflicts_with = "arrays")]
    pub all: bool,
    /// Show progress until the scrub finishes, then record the result. Exit code:
    /// 0 no errors, 2 errors found, 1 it could not run
    #[arg(short, long)]
    pub follow: bool,
    /// Stop a running scrub
    #[arg(long, conflicts_with = "follow")]
    pub stop: bool,
}

/// How an array is scrubbed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    Zfs(String),
    /// md device name (`md0`).
    Md(String),
    /// Mount point of the filesystem.
    Btrfs(String),
    Snapraid,
}

impl Kind {
    fn backend(&self) -> &'static str {
        match self {
            Kind::Zfs(_) => "zfs",
            Kind::Md(_) => "mdadm",
            Kind::Btrfs(_) => "btrfs",
            Kind::Snapraid => "snapraid",
        }
    }
}

/// What to scrub for an array, or why there is nothing to.
pub(crate) fn kind(a: &Array) -> Result<Kind, String> {
    let b = a.backends.as_slice();
    if b.contains(&Backend::Snapraid) {
        return Ok(Kind::Snapraid);
    }
    match b {
        [Backend::Zfs] => Ok(Kind::Zfs(a.name.clone())),
        [Backend::Mdadm] => {
            let dev = a.device.clone().unwrap_or_else(|| a.name.clone());
            let dev = dev.trim_start_matches("/dev/").to_string();
            if a.layout.starts_with("raid0") || a.layout.starts_with("linear") {
                return Err(format!(
                    "{} is {}: no copies or parity to check against",
                    a.name, a.layout
                ));
            }
            Ok(Kind::Md(dev))
        }
        [Backend::Btrfs] => match &a.mountpoint {
            Some(m) => Ok(Kind::Btrfs(m.clone())),
            None => Err(format!(
                "{} isn't mounted; btrfs scrubs a mounted filesystem (bp btrfs mount)",
                a.name
            )),
        },
        [Backend::Lvm] => Err(format!(
            "{} is an LVM volume group: LVM has no checksums or parity; scrub the md array under it",
            a.name
        )),
        [Backend::Mergerfs] => Err(format!(
            "{} is a mergerfs pool without SnapRAID: there is no parity to scrub",
            a.name
        )),
        _ => Err(format!("bp can't scrub {}", a.name)),
    }
}

/// One look at a scrub.
#[derive(Debug, Clone, Default, PartialEq)]
struct Status {
    running: bool,
    percent: Option<f64>,
    /// Errors the last (or running) scrub found.
    errors: Option<u64>,
    /// Errors it repaired (btrfs corrected, md n/a).
    corrected: Option<u64>,
    /// Something else is going on that blocks a scrub (md resync).
    busy: Option<String>,
}

fn status(c: &Ctx, a: &Array, k: &Kind) -> Status {
    match k {
        Kind::Zfs(pool) => c
            .host
            .run(&["zpool", "status", "-p", pool])
            .map(|o| zfs_status(&o.stdout))
            .unwrap_or_default(),
        Kind::Md(dev) => {
            let r = |f: &str| {
                c.host
                    .read(&format!("/sys/block/{dev}/md/{f}"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            md_status(&r("sync_action"), &r("sync_completed"), &r("mismatch_cnt"))
        }
        Kind::Btrfs(mp) => {
            let out = c
                .read(&["btrfs", "scrub", "status", "-R", mp])
                .unwrap_or_default();
            btrfs_status(&out, a.used)
        }
        Kind::Snapraid => Status::default(),
    }
}

fn zfs_status(text: &str) -> Status {
    // The scan: line and the lines under it, up to config:.
    let mut scan = String::new();
    let mut on = false;
    for l in text.lines() {
        let t = l.trim();
        if let Some(r) = t.strip_prefix("scan:") {
            on = true;
            scan.push_str(r);
            continue;
        }
        if on {
            if t.contains(':') && !t.contains('%') && !t.contains("scanned") {
                break;
            }
            scan.push(' ');
            scan.push_str(t);
        }
    }
    let scan = scan.trim();
    let running = scan.starts_with("scrub in progress");
    let percent = scan
        .split_whitespace()
        .collect::<Vec<_>>()
        .windows(2)
        .find(|w| w[1].starts_with("done"))
        .and_then(|w| w[0].trim_end_matches('%').parse().ok());
    let errors = scan
        .strip_prefix("scrub repaired")
        .and_then(|r| r.split(" with ").nth(1))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|e| e.parse().ok());
    let busy = scan
        .starts_with("resilver in progress")
        .then(|| "resilvering".to_string());
    Status {
        running,
        percent: if running { percent } else { None },
        errors,
        corrected: None,
        busy,
    }
}

fn md_status(action: &str, completed: &str, mismatch: &str) -> Status {
    let percent = completed.split_once('/').and_then(|(a, b)| {
        let (a, b): (f64, f64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        (b > 0.0).then(|| a * 100.0 / b)
    });
    let running = matches!(action, "check" | "repair");
    let busy = match action {
        "idle" | "check" | "repair" | "" => None,
        other => Some(other.to_string()),
    };
    Status {
        running,
        percent: if running { percent } else { None },
        errors: mismatch.parse().ok(),
        corrected: None,
        busy,
    }
}

fn btrfs_status(text: &str, used: Option<u64>) -> Status {
    let mut kv: HashMap<&str, &str> = HashMap::new();
    for l in text.lines() {
        if let Some((k, v)) = l.split_once(':') {
            kv.insert(k.trim(), v.trim());
        }
    }
    let num = |k: &str| kv.get(k).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let running = kv.get("Status").is_some_and(|s| *s == "running");
    let done = num("data_bytes_scrubbed") + num("tree_bytes_scrubbed");
    let percent = used
        .filter(|u| *u > 0)
        .map(|u| (done as f64 * 100.0 / u as f64).min(99.9));
    let errors = [
        "read_errors",
        "csum_errors",
        "verify_errors",
        "super_errors",
    ]
    .iter()
    .map(|k| num(k))
    .sum::<u64>();
    let seen = kv.contains_key("Status");
    Status {
        running,
        percent: if running { percent } else { None },
        errors: seen.then_some(errors),
        corrected: seen.then(|| num("corrected_errors")),
        busy: None,
    }
}

/// The last scrub bp recorded per array: (unix time, status, errors).
pub fn recorded(host: &dyn crate::host::Host) -> HashMap<String, (i64, String, Option<u64>)> {
    let mut out = HashMap::new();
    for l in host.read(crate::HISTORY).unwrap_or_default().lines() {
        let Ok(v) = serde_json::from_str::<Value>(l) else {
            continue;
        };
        if v["kind"] != "scrub" {
            continue;
        }
        let (Some(a), Some(t)) = (v["array"].as_str(), v["t"].as_i64()) else {
            continue;
        };
        let st = v["status"].as_str().unwrap_or("").to_string();
        out.insert(a.to_string(), (t, st, v["errors"].as_u64()));
    }
    out
}

fn record(c: &Ctx, a: &str, k: &Kind, status: &str, errors: Option<u64>) {
    if c.exec.dry_run {
        return;
    }
    let now = timeutil::now();
    let rec = json!({"time": timeutil::rfc3339(now), "t": now, "kind": "scrub", "array": a,
                     "backend": k.backend(), "status": status, "errors": errors});
    crate::disk_check::append_line(std::path::Path::new(crate::HISTORY), &rec.to_string());
}

pub fn run(c: &Ctx, args: &ScrubArgs) -> Result<u8, String> {
    let inv = crate::detect::inventory(c.host);
    if args.arrays.is_empty() && !args.all {
        return list(c, &inv.arrays);
    }
    let mut targets: Vec<(&Array, Kind)> = vec![];
    if args.all {
        for a in &inv.arrays {
            if let Ok(k) = kind(a) {
                targets.push((a, k));
            }
        }
        if targets.is_empty() {
            return Err("no array here has anything to scrub".into());
        }
    } else {
        for n in &args.arrays {
            let a = inv
                .arrays
                .iter()
                .find(|a| &a.name == n)
                .ok_or_else(|| format!("no array {n}; see bp array ls"))?;
            targets.push((a, kind(a)?));
        }
    }
    if args.stop {
        return stop(c, &targets);
    }
    let mut started: Vec<(&Array, Kind)> = vec![];
    let mut worst = 0u8;
    for (a, k) in targets {
        let st = status(c, a, &k);
        if let Some(b) = &st.busy {
            say(
                c,
                json!({"type": "skipped", "array": a.name, "reason": b}),
                &format!("{}: not scrubbing, the array is busy ({b})", a.name),
            );
            worst = worst.max(1);
            continue;
        }
        if st.running {
            say(
                c,
                json!({"type": "running", "array": a.name, "percent": st.percent}),
                &format!("{}: a scrub is already running{}", a.name, pct(st.percent)),
            );
            started.push((a, k));
            continue;
        }
        if k == Kind::Snapraid {
            // snapraid scrub runs in the foreground: its own output is the progress.
            let mut p = Plan::new(format!("scrub {} (snapraid scrub)", a.name));
            p.run(&["snapraid", "scrub"]);
            let code = c.execute(&p)?;
            if c.exec.dry_run {
                continue;
            }
            let errs = c
                .host
                .run_root(&["snapraid", "status"])
                .map(|o| snapraid_errors(&o.stdout));
            let errs = if code == 0 { errs.flatten() } else { None };
            let status = if code == 0 { "finished" } else { "failed" };
            record(c, &a.name, &k, status, errs);
            worst = worst.max(result(c, &a.name, code == 0, errs, None));
            continue;
        }
        let mut p = Plan::new(format!("scrub {}", a.name));
        let argv: Vec<String> = match &k {
            Kind::Zfs(pool) => vec!["zpool".into(), "scrub".into(), pool.clone()],
            Kind::Md(dev) => vec![
                "sh".into(),
                "-c".into(),
                format!("echo check > /sys/block/{dev}/md/sync_action"),
            ],
            Kind::Btrfs(mp) => vec!["btrfs".into(), "scrub".into(), "start".into(), mp.clone()],
            Kind::Snapraid => unreachable!(),
        };
        p.run(&argv.iter().map(String::as_str).collect::<Vec<_>>());
        c.execute(&p)?;
        if c.exec.dry_run {
            continue;
        }
        record(c, &a.name, &k, "started", None);
        if !args.follow {
            say(
                c,
                json!({"type": "started", "array": a.name}),
                &format!(
                    "{}: scrub started; follow it with: bp scrub {} --follow",
                    a.name, a.name
                ),
            );
        }
        started.push((a, k));
    }
    if args.follow && !c.exec.dry_run && !started.is_empty() {
        worst = worst.max(follow(c, &started));
    }
    Ok(worst)
}

fn pct(p: Option<f64>) -> String {
    p.map(|p| format!(", {p:.1}% done")).unwrap_or_default()
}

fn snapraid_errors(status: &str) -> Option<u64> {
    if status.contains("No error detected") {
        return Some(0);
    }
    // "WARNING! There are 3 errors at blocks ..." / "DANGER! In the array there are 3 errors!"
    status.lines().find_map(|l| {
        let w: Vec<&str> = l.split_whitespace().collect();
        w.windows(2)
            .find(|p| p[1].starts_with("error"))
            .and_then(|p| p[0].parse().ok())
    })
}

fn say(c: &Ctx, j: Value, text: &str) {
    if c.json() {
        let mut j = j;
        j["version"] = json!(JSON_VERSION);
        println!("{j}");
    } else {
        println!("{text}");
    }
}

/// Print one array's result; its exit code (0 clean, 2 errors, 1 didn't finish).
fn result(c: &Ctx, name: &str, finished: bool, errors: Option<u64>, corrected: Option<u64>) -> u8 {
    let (code, text) = match (finished, errors) {
        (false, _) => (1, format!("{name}: scrub did not finish")),
        (true, Some(e)) if e > 0 => (
            2,
            format!(
                "{name}: scrub finished: {e} error{}{}",
                if e == 1 { "" } else { "s" },
                corrected
                    .filter(|x| *x > 0)
                    .map(|x| format!(" ({x} corrected)"))
                    .unwrap_or_default()
            ),
        ),
        (true, _) => (0, format!("{name}: scrub finished, no errors")),
    };
    say(
        c,
        json!({"type": "result", "array": name, "finished": finished, "errors": errors, "corrected": corrected}),
        &text,
    );
    code
}

fn poll_every() -> Duration {
    std::env::var("BP_POLL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(5))
}

/// Poll every running scrub until all have finished; print progress as it moves.
fn follow(c: &Ctx, runs: &[(&Array, Kind)]) -> u8 {
    use std::io::Write;
    let tty = !c.json() && std::io::IsTerminal::is_terminal(&std::io::stdout());
    let single = runs.len() == 1;
    let mut last: Vec<Option<i64>> = vec![None; runs.len()];
    let mut done = vec![false; runs.len()];
    let mut worst = 0u8;
    let start = Instant::now();
    // Btrfs reports "running" a moment after start; md may show idle before it begins.
    std::thread::sleep(Duration::from_millis(500));
    loop {
        for (i, (a, k)) in runs.iter().enumerate() {
            if done[i] {
                continue;
            }
            let st = status(c, a, k);
            if st.running {
                let p = st.percent.map(|p| p.floor() as i64);
                if tty && single {
                    print!("\r{}: scrubbing{}   ", a.name, pct(st.percent));
                    let _ = std::io::stdout().flush();
                } else if p != last[i] && p.is_none_or(|p| last[i].is_none_or(|l| p - l >= 5)) {
                    say(
                        c,
                        json!({"type": "progress", "array": a.name, "percent": st.percent}),
                        &format!("{}: scrubbing{}", a.name, pct(st.percent)),
                    );
                    last[i] = p;
                }
                continue;
            }
            if tty && single {
                println!();
            }
            done[i] = true;
            let finished = st.busy.is_none();
            record(
                c,
                &a.name,
                k,
                if finished { "finished" } else { "stopped" },
                st.errors,
            );
            worst = worst.max(result(c, &a.name, finished, st.errors, st.corrected));
        }
        if done.iter().all(|d| *d) {
            return worst;
        }
        // A short first wait so a small array's result shows quickly.
        let wait = if start.elapsed() < Duration::from_secs(10) {
            Duration::from_secs(1)
        } else {
            poll_every()
        };
        std::thread::sleep(wait);
    }
}

fn stop(c: &Ctx, targets: &[(&Array, Kind)]) -> Result<u8, String> {
    for (a, k) in targets {
        let st = status(c, a, k);
        if !st.running {
            say(
                c,
                json!({"type": "not-running", "array": a.name}),
                &format!("{}: no scrub running", a.name),
            );
            continue;
        }
        let mut p = Plan::new(format!("stop the scrub of {}", a.name));
        let argv: Vec<String> = match k {
            Kind::Zfs(pool) => vec!["zpool".into(), "scrub".into(), "-s".into(), pool.clone()],
            Kind::Md(dev) => vec![
                "sh".into(),
                "-c".into(),
                format!("echo idle > /sys/block/{dev}/md/sync_action"),
            ],
            Kind::Btrfs(mp) => vec!["btrfs".into(), "scrub".into(), "cancel".into(), mp.clone()],
            Kind::Snapraid => {
                return Err("snapraid scrub runs in the foreground; press Ctrl-C".into());
            }
        };
        p.run(&argv.iter().map(String::as_str).collect::<Vec<_>>());
        c.execute(&p)?;
        record(c, &a.name, k, "stopped", None);
    }
    Ok(0)
}

/// `bp scrub` alone: every array, whether it can be scrubbed, what is running and the
/// last scrub.
fn list(c: &Ctx, arrays: &[Array]) -> Result<u8, String> {
    let rec = recorded(c.host);
    let now = timeutil::now();
    let mut rows = vec![];
    let mut js = vec![];
    for a in arrays {
        let k = kind(a);
        let st = k.as_ref().ok().map(|k| status(c, a, k));
        let (last_t, last_err) = last_scrub(a, &rec);
        let state = match (&k, &st) {
            (Err(_), _) => "-".to_string(),
            (_, Some(s)) if s.running => format!("scrubbing{}", pct(s.percent)),
            (_, Some(s)) if s.busy.is_some() => {
                format!("busy: {}", s.busy.clone().unwrap_or_default())
            }
            _ => "idle".to_string(),
        };
        let last = match (&k, last_t) {
            (Err(_), _) => "nothing to scrub".to_string(),
            (_, Some(t)) => format!(
                "{}{}",
                timeutil::ago(now - t),
                last_err
                    .map(|e| format!(", {e} error{}", if e == 1 { "" } else { "s" }))
                    .unwrap_or_default()
            ),
            (_, None) => "never (that bp knows of)".to_string(),
        };
        js.push(json!({"array": a.name, "backend": k.as_ref().ok().map(|k| k.backend()),
                       "scrubbable": k.is_ok(), "running": st.as_ref().is_some_and(|s| s.running),
                       "percent": st.as_ref().and_then(|s| s.percent), "last_scrub": last_t.map(timeutil::rfc3339),
                       "last_errors": last_err, "reason": k.as_ref().err()}));
        rows.push(vec![a.name.clone(), state, last]);
    }
    if c.json() {
        println!("{}", json!({"version": JSON_VERSION, "arrays": js}));
        return Ok(0);
    }
    if rows.is_empty() {
        println!("no arrays");
        return Ok(0);
    }
    let mut t = vec![vec!["ARRAY".to_string(), "SCRUB".into(), "LAST".into()]];
    t.extend(rows);
    print!("{}", crate::render::indent(&crate::render::table(&t)));
    println!("\nStart one: bp scrub NAME [--follow], or bp scrub --all");
    Ok(0)
}

/// Time and errors of an array's last scrub: ZFS remembers its own; for the others,
/// what bp recorded (a started scrub counts from when it started).
pub fn last_scrub(
    a: &Array,
    rec: &HashMap<String, (i64, String, Option<u64>)>,
) -> (Option<i64>, Option<u64>) {
    if a.backends == [Backend::Zfs] {
        return (a.last_scrub_time, a.scrub_errors);
    }
    match rec.get(&a.name) {
        Some((t, st, e)) if st != "stopped" && st != "failed" => (Some(*t), *e),
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zfs_scan_lines() {
        let running = "  pool: tank\n state: ONLINE\n  scan: scrub in progress since Sun Dec 13 02:00:01 2026\n\t1.20T / 3.00T scanned at 400M/s, 900G / 3.00T issued at 300M/s\n\t0B repaired, 29.30% done, 02:10:00 to go\nconfig:\n";
        let s = zfs_status(running);
        assert!(s.running);
        assert_eq!(s.percent, Some(29.3));
        let done = "  scan: scrub repaired 0B in 01:02:03 with 2 errors on Sun Dec 13 03:02:04 2026\nconfig:\n";
        let s = zfs_status(done);
        assert!(!s.running);
        assert_eq!(s.errors, Some(2));
        let rs = "  scan: resilver in progress since Sun Dec 13 02:00:01 2026\nconfig:\n";
        assert_eq!(zfs_status(rs).busy.as_deref(), Some("resilvering"));
    }

    #[test]
    fn md_sysfs() {
        let s = md_status("check", "1024 / 4096", "0");
        assert!(s.running);
        assert_eq!(s.percent, Some(25.0));
        let s = md_status("idle", "none", "128");
        assert!(!s.running);
        assert_eq!(s.errors, Some(128));
        assert_eq!(
            md_status("recover", "1 / 2", "0").busy.as_deref(),
            Some("recover")
        );
    }

    #[test]
    fn btrfs_raw() {
        let out = "UUID: x\nScrub started: Thu Dec 17 20:00:00 2026\nStatus: finished\nDuration: 0:00:01\n\tdata_bytes_scrubbed: 1000\n\ttree_bytes_scrubbed: 24\n\tread_errors: 0\n\tcsum_errors: 3\n\tverify_errors: 0\n\tsuper_errors: 0\n\tcorrected_errors: 3\n";
        let s = btrfs_status(out, Some(2048));
        assert!(!s.running);
        assert_eq!(s.errors, Some(3));
        assert_eq!(s.corrected, Some(3));
        let s = btrfs_status(&out.replace("finished", "running"), Some(2048));
        assert!(s.running);
        assert_eq!(s.percent, Some(50.0));
    }

    #[test]
    fn snapraid_status_errors() {
        assert_eq!(snapraid_errors("...\nNo error detected.\n"), Some(0));
        assert_eq!(
            snapraid_errors("WARNING! There are 3 errors at blocks 10-12\n"),
            Some(3)
        );
    }
}
