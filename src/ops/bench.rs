//! `bp bench`: a basic, repeatable benchmark with fio. bp picks sound fio settings,
//! runs fio once (one job per test, one after the other) and summarizes fio's JSON.
//! No benchmark engine of its own.

use std::path::PathBuf;

use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::Ctx;
use crate::ask::{self, Fill};
use crate::model::JSON_VERSION;
use crate::render::size;

#[derive(Args, Debug, Clone)]
#[command(after_help = "Examples:
  bp bench /srv/tank              a mounted volume: a test file inside it, removed after
  bp bench tank --quick           an array or volume by name; 10 s per test, 1 GiB file
  bp bench sdf                    a raw disk: the write tests erase it (type its name)
  bp bench sdf --tests randread,read   a raw disk, read only (works on a disk in use)
  bp bench /srv/tank --compare    show the change against the last run on the same target
  bp bench /srv/tank --fio-args '--numjobs=4'   extra fio options for every test
  bp bench --fio-job my.fio       your own fio job file; bp only summarizes it
Tests: randread, randwrite (4K, queue depth 32), read, write (1M, queue depth 8).
Exit code: 0 done, 1 fio failed or could not run")]
pub struct BenchArgs {
    /// Mount path, array or volume name, or a disk (left out: picked)
    pub target: Option<String>,
    /// 10 s per test and a 1 GiB test file: a rough number, fast
    #[arg(long)]
    pub quick: bool,
    /// Seconds per test (default 30)
    #[arg(long, value_name = "SECS")]
    pub runtime: Option<u64>,
    /// Test file size, fio style (8G, 512M; default 2x RAM so caches don't inflate the numbers)
    #[arg(long)]
    pub size: Option<String>,
    /// Which tests, comma separated (default: all four)
    #[arg(long, value_delimiter = ',')]
    pub tests: Vec<String>,
    /// Extra fio options added to every test, e.g. '--numjobs=4 --ioengine=io_uring'
    #[arg(long, allow_hyphen_values = true, value_name = "OPTIONS")]
    pub fio_args: Option<String>,
    /// Run this fio job file instead of bp's tests (TARGET is not used)
    #[arg(long, value_name = "FILE", conflicts_with_all = ["tests", "quick", "size", "runtime"])]
    pub fio_job: Option<PathBuf>,
    /// Write fio's full JSON output to this file
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Compare with the last run on the same target (from the history), or with a
    /// saved `bp bench --json` file
    #[arg(long, num_args = 0..=1, default_missing_value = "last", value_name = "FILE")]
    pub compare: Option<String>,
}

pub struct Test {
    pub name: &'static str,
    pub label: &'static str,
    rw: &'static str,
    bs: &'static str,
    depth: u32,
}

pub const TESTS: &[Test] = &[
    Test {
        name: "randread",
        label: "random read 4K, QD32",
        rw: "randread",
        bs: "4k",
        depth: 32,
    },
    Test {
        name: "randwrite",
        label: "random write 4K, QD32",
        rw: "randwrite",
        bs: "4k",
        depth: 32,
    },
    Test {
        name: "read",
        label: "sequential read 1M, QD8",
        rw: "read",
        bs: "1M",
        depth: 8,
    },
    Test {
        name: "write",
        label: "sequential write 1M, QD8",
        rw: "write",
        bs: "1M",
        depth: 8,
    },
];

fn writes(t: &Test) -> bool {
    t.rw.contains("write")
}

/// One test's numbers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Result1 {
    pub test: String,
    pub label: String,
    pub iops: f64,
    /// MB/s (10^6 bytes).
    pub mbps: f64,
    /// Completion latency percentiles, microseconds.
    pub p50_us: Option<f64>,
    pub p99_us: Option<f64>,
}

/// What is benchmarked.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// A directory on a mounted filesystem: a test file inside it.
    Dir {
        path: String,
        fs: String,
        avail: u64,
    },
    /// A whole disk (kernel name).
    Disk(String),
}

impl Target {
    fn name(&self) -> String {
        match self {
            Target::Dir { path, .. } => path.clone(),
            Target::Disk(d) => format!("/dev/{d}"),
        }
    }
}

/// fio's arguments for bp's tests. The global options come first, then one job per
/// test with `--stonewall` so they run one after the other.
pub fn fio_argv(
    target: &Target,
    tests: &[&Test],
    runtime: u64,
    size: Option<&str>,
    extra: &[String],
) -> Vec<String> {
    let mut v: Vec<String> = vec![
        "fio".into(),
        "--output-format=json".into(),
        "--ioengine=libaio".into(),
        "--time_based".into(),
        format!("--runtime={runtime}"),
        "--ramp_time=2".into(),
        "--group_reporting".into(),
        "--randrepeat=0".into(),
    ];
    match target {
        Target::Dir { path, fs, .. } => {
            v.push(format!(
                "--filename={}/.bp-bench.tmp",
                path.trim_end_matches('/')
            ));
            // ZFS before 2.3 ignores O_DIRECT (the ARC caches anyway; the file is
            // 2x RAM for that); other filesystems take it.
            v.push(format!("--direct={}", if fs == "zfs" { 0 } else { 1 }));
        }
        Target::Disk(d) => {
            v.push(format!("--filename=/dev/{d}"));
            v.push("--direct=1".into());
            if !tests.iter().any(|t| writes(t)) {
                v.push("--readonly".into());
            }
        }
    }
    if let Some(s) = size {
        v.push(format!("--size={s}"));
    }
    v.extend(extra.iter().cloned());
    for t in tests {
        v.push(format!("--name={}", t.name));
        v.push(format!("--rw={}", t.rw));
        v.push(format!("--bs={}", t.bs));
        v.push(format!("--iodepth={}", t.depth));
        v.push("--stonewall".into());
    }
    v
}

fn percentile(clat: &Value, p: &str) -> Option<f64> {
    clat.get("percentile")?
        .get(p)?
        .as_f64()
        .map(|ns| ns / 1000.0)
}

/// The numbers from fio's JSON, one row per job (the direction that did I/O; a mixed
/// job gives a row per direction).
pub fn parse(fio: &str) -> Result<Vec<Result1>, String> {
    // fio may print warnings before the JSON.
    let start = fio.find('{').ok_or("fio printed no JSON")?;
    let v: Value = serde_json::from_str(&fio[start..]).map_err(|e| format!("fio's JSON: {e}"))?;
    let jobs = v["jobs"].as_array().ok_or("fio's JSON has no jobs")?;
    let mut out = vec![];
    for j in jobs {
        let name = j["jobname"].as_str().unwrap_or("?").to_string();
        if j["error"].as_i64().unwrap_or(0) != 0 {
            return Err(format!("fio job {name} failed (error {})", j["error"]));
        }
        let dirs: Vec<&str> = ["read", "write"]
            .into_iter()
            .filter(|d| j[d]["io_bytes"].as_u64().unwrap_or(0) > 0)
            .collect();
        for d in &dirs {
            let x = &j[*d];
            let label = TESTS
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.label.to_string())
                .unwrap_or_else(|| format!("{name} ({d})"));
            let clat = &x["clat_ns"];
            out.push(Result1 {
                test: if dirs.len() > 1 {
                    format!("{name}-{d}")
                } else {
                    name.clone()
                },
                label,
                iops: x["iops"].as_f64().unwrap_or(0.0),
                // fio's bw is KiB/s.
                mbps: x["bw"].as_f64().unwrap_or(0.0) * 1024.0 / 1e6,
                p50_us: percentile(clat, "50.000000"),
                p99_us: percentile(clat, "99.000000"),
            });
        }
    }
    Ok(out)
}

fn iops(v: f64) -> String {
    if v >= 10_000.0 {
        format!("{:.1}k", v / 1000.0)
    } else {
        format!("{v:.0}")
    }
}

fn lat(us: Option<f64>) -> String {
    match us {
        Some(u) if u >= 1000.0 => format!("{:.1} ms", u / 1000.0),
        Some(u) => format!("{u:.0} µs"),
        None => "-".into(),
    }
}

fn change(new: f64, old: f64) -> String {
    if old <= 0.0 {
        return "-".into();
    }
    format!("{:+.0}%", (new - old) / old * 100.0)
}

/// The results as a table; with an earlier run, a change column (IOPS for the 4K
/// tests, MB/s for the others).
pub fn table(rows: &[Result1], before: Option<&[Result1]>) -> String {
    let mut t = vec![vec![
        "TEST".to_string(),
        "IOPS".into(),
        "MB/s".into(),
        "LAT p50".into(),
        "LAT p99".into(),
    ]];
    if before.is_some() {
        t[0].push("CHANGE".into());
    }
    for r in rows {
        let mut row = vec![
            r.label.clone(),
            iops(r.iops),
            format!("{:.1}", r.mbps),
            lat(r.p50_us),
            lat(r.p99_us),
        ];
        if let Some(b) = before {
            row.push(match b.iter().find(|x| x.test == r.test) {
                Some(o) if r.label.contains("4K") => change(r.iops, o.iops),
                Some(o) => change(r.mbps, o.mbps),
                None => "-".into(),
            });
        }
        t.push(row);
    }
    crate::render::table(&t)
}

fn mem_total(c: &Ctx) -> Option<u64> {
    c.host
        .read("/proc/meminfo")?
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))
        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
        .map(|kb| kb * 1024)
}

/// A directory's filesystem type and free bytes.
fn dir_info(c: &Ctx, path: &str) -> Option<(String, u64)> {
    let o = c
        .host
        .run(&["df", "-B1", "--output=fstype,avail", path])
        .filter(|o| o.ok)?;
    let l = o.stdout.lines().nth(1)?;
    let mut w = l.split_whitespace();
    Some((w.next()?.to_string(), w.next()?.parse().ok()?))
}

fn dir_target(c: &Ctx, path: &str) -> Result<Target, String> {
    let (fs, avail) =
        dir_info(c, path).ok_or_else(|| format!("{path}: not a directory bp can read"))?;
    Ok(Target::Dir {
        path: path.to_string(),
        fs,
        avail,
    })
}

/// What the user named: a path, an array or volume (its mount point), or a disk.
fn resolve(c: &Ctx, inv: &crate::model::Inventory, given: &str) -> Result<Target, String> {
    if given.starts_with('/') && !given.starts_with("/dev/") {
        return dir_target(c, given);
    }
    if let Some(a) = inv.arrays.iter().find(|a| a.name == given) {
        let mp = a
            .mountpoint
            .clone()
            .or_else(|| a.volumes.iter().find_map(|v| v.mountpoint.clone()))
            .ok_or_else(|| format!("{given} isn't mounted; name a mounted volume or a path"))?;
        return dir_target(c, &mp);
    }
    if let Some(v) = inv
        .arrays
        .iter()
        .flat_map(|a| a.volumes.iter())
        .chain(inv.volumes.iter())
        .find(|v| v.name == given)
    {
        let mp = v
            .mountpoint
            .clone()
            .ok_or_else(|| format!("{given} isn't mounted"))?;
        return dir_target(c, &mp);
    }
    let m = c.machine();
    let d = crate::safety::resolve(&m, c.host, given)?;
    if !matches!(d.typ.as_str(), "disk" | "loop") {
        return Err(format!(
            "{given} is a {}; bench a mounted path or a whole disk",
            d.typ
        ));
    }
    Ok(Target::Disk(d.kname))
}

/// The mounted volumes and the disks, for the picker.
fn choices(inv: &crate::model::Inventory) -> Vec<ask::Item> {
    let mut rows = vec![];
    for v in inv
        .arrays
        .iter()
        .flat_map(|a| a.volumes.iter())
        .chain(inv.volumes.iter())
    {
        if let Some(mp) = &v.mountpoint {
            if !rows.iter().any(|r: &Vec<String>| &r[0] == mp) {
                rows.push(vec![
                    mp.clone(),
                    v.name.clone(),
                    "test file, removed after".into(),
                ]);
            }
        }
    }
    for d in &inv.disks {
        let what = if d.is_free() && d.used_by.is_empty() {
            "raw disk: write tests erase it"
        } else {
            "raw disk in use: read tests only (--tests randread,read)"
        };
        rows.push(vec![d.name.clone(), size(d.size), what.into()]);
    }
    ask::rows(rows)
}

fn last_in_history(target: &str) -> Option<Vec<Result1>> {
    let text = std::fs::read_to_string(crate::HISTORY).ok()?;
    text.lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["kind"] == "bench" && v["target"] == target)
        .and_then(|v| serde_json::from_value(v["results"].clone()).ok())
}

fn from_file(path: &str) -> Result<Vec<Result1>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    if v["kind"] != "bench" {
        return Err(format!("{path} isn't a bp bench --json result"));
    }
    serde_json::from_value(v["results"].clone()).map_err(|e| format!("{path}: {e}"))
}

fn confirm_erase(c: &Ctx, disk: &str) -> Result<(), String> {
    if c.exec.yes {
        return Ok(());
    }
    if !ask::can_ask(c) {
        return Err(format!(
            "the write tests erase everything on {disk}; add --yes (or --tests randread,read for read only)"
        ));
    }
    eprint!("The write tests erase everything on {disk}. Type {disk} to continue: ");
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.trim() == disk {
        Ok(())
    } else {
        Err("not confirmed; nothing changed".into())
    }
}

/// `bp bench`.
pub fn run(c: &Ctx, a: &BenchArgs) -> Result<u8, String> {
    if !c.host.has("fio") {
        return Err(crate::doctor::hint(c.host, "fio"));
    }
    let extra: Vec<String> = a
        .fio_args
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(String::from)
        .collect();
    let (argv, target_name, info) = if let Some(job) = &a.fio_job {
        let mut v = vec![
            "fio".to_string(),
            "--output-format=json".into(),
            job.display().to_string(),
        ];
        v.extend(extra);
        (v, format!("job {}", job.display()), json!({"job": job}))
    } else {
        let inv = crate::detect::inventory(c.host);
        let mut f = Fill::new(c);
        let given = f.pick(
            &a.target,
            "target",
            "what to benchmark",
            choices(&inv),
            None,
        )?;
        f.done();
        let target = resolve(c, &inv, &given)?;
        let tests: Vec<&Test> = if a.tests.is_empty() {
            TESTS.iter().collect()
        } else {
            a.tests
                .iter()
                .map(|n| {
                    TESTS.iter().find(|t| t.name == n.as_str()).ok_or_else(|| {
                        format!("no test {n}; tests: randread, randwrite, read, write")
                    })
                })
                .collect::<Result<_, _>>()?
        };
        let runtime = a.runtime.unwrap_or(if a.quick { 10 } else { 30 });
        let mut notes = vec![];
        let size = match &target {
            Target::Dir { fs, avail, .. } => {
                let want = match (&a.size, a.quick) {
                    (Some(s), _) => Some(s.clone()),
                    (None, true) => Some("1G".to_string()),
                    (None, false) => mem_total(c).map(|m| format!("{}", m * 2)),
                };
                // Leave a fifth of the free space.
                let room = avail / 5 * 4;
                let bytes = want.as_deref().and_then(crate::ops::zfs::parse_size);
                let s = match (want, bytes) {
                    (Some(_), Some(b)) if b > room => {
                        notes.push(format!(
                            "only {} free: the test file is {} (smaller than 2x RAM, so caches can make the numbers look better)",
                            size(*avail),
                            size(room)
                        ));
                        room.to_string()
                    }
                    (Some(w), _) => w,
                    (None, _) => "4G".to_string(),
                };
                if room < 64 << 20 {
                    return Err(format!(
                        "only {} free on {}; bp needs room for a test file",
                        size(*avail),
                        target.name()
                    ));
                }
                if fs == "zfs" {
                    notes.push(
                        "ZFS: no direct I/O; the file is big so the ARC can't hold it".into(),
                    );
                }
                Some(s)
            }
            Target::Disk(d) => {
                if tests.iter().any(|t| writes(t)) {
                    let m = c.machine();
                    if let Some(why) = crate::safety::system_use(&m, d) {
                        return Err(format!("{d} is this box's system disk ({why})"));
                    }
                    let uses = crate::safety::active_uses(&m, d);
                    if !uses.is_empty() {
                        return Err(format!(
                            "{d} is in use ({}); the write tests would erase it. Read only: --tests randread,read",
                            uses.join(", ")
                        ));
                    }
                }
                a.size.clone()
            }
        };
        let argv = fio_argv(&target, &tests, runtime, size.as_deref(), &extra);
        let info = json!({"tests": tests.iter().map(|t| t.name).collect::<Vec<_>>(), "runtime": runtime,
                          "size": size, "fs": match &target { Target::Dir { fs, .. } => Some(fs.clone()), _ => None }});
        if !c.json() && !c.exec.dry_run {
            let what = match &target {
                Target::Dir { fs, .. } => format!(
                    "a {} test file on {fs}",
                    size.as_deref()
                        .and_then(crate::ops::zfs::parse_size)
                        .map(crate::render::size)
                        .unwrap_or_else(|| "4G".into())
                ),
                Target::Disk(_) => "the raw disk".into(),
            };
            let first = if matches!(target, Target::Dir { .. }) {
                " (writing the test file first takes longer)"
            } else {
                ""
            };
            println!(
                "bench {}: {} test{} x {runtime} s on {what}; about {} min{first}",
                target.name(),
                tests.len(),
                if tests.len() == 1 { "" } else { "s" },
                (tests.len() as u64 * (runtime + 2)).div_ceil(60)
            );
            for n in &notes {
                println!("note: {n}");
            }
        }
        if let Target::Disk(d) = &target {
            if tests.iter().any(|t| writes(t)) && !c.exec.dry_run {
                confirm_erase(c, d)?;
            }
        }
        (argv, target.name(), info)
    };

    if c.exec.dry_run {
        let shown: Vec<String> = argv.iter().map(|s| crate::plan::quote(s)).collect();
        if c.json() {
            super::print_json(json!({"version": JSON_VERSION, "dry_run": true, "argv": argv}));
        } else {
            println!("$ {}", shown.join(" "));
        }
        return Ok(0);
    }
    let before = match a.compare.as_deref() {
        Some("last") => last_in_history(&target_name),
        Some(p) => Some(from_file(p)?),
        None => None,
    };
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let o = c.host.run_root(&refs);
    // The test file goes whatever happened.
    if let Some(f) = argv.iter().find_map(|a| a.strip_prefix("--filename=")) {
        if f.ends_with("/.bp-bench.tmp") {
            let _ = c.host.run_root(&["rm", "-f", f]);
        }
    }
    let o = o.ok_or_else(|| crate::doctor::hint(c.host, "fio"))?;
    if let Some(p) = &a.output {
        std::fs::write(p, &o.stdout).map_err(|e| format!("{}: {e}", p.display()))?;
    }
    if !o.ok {
        let why = o
            .stderr
            .lines()
            .chain(o.stdout.lines())
            .find(|l| !l.trim().is_empty())
            .unwrap_or("fio failed")
            .to_string();
        return Err(format!("fio: {why}"));
    }
    let rows = parse(&o.stdout)?;
    let time = crate::timeutil::rfc3339(crate::timeutil::now());
    let mut rec = json!({"time": time, "kind": "bench", "target": target_name, "results": rows});
    if let (Some(r), Value::Object(i)) = (rec.as_object_mut(), info) {
        r.extend(i);
    }
    crate::disk_check::append_line(std::path::Path::new(crate::HISTORY), &rec.to_string());
    if c.json() {
        let mut out = rec.clone();
        out["version"] = json!(JSON_VERSION);
        if let Some(b) = &before {
            out["compare"] = json!(b);
        }
        super::print_json(out);
    } else {
        print!("{}", table(&rows, before.as_deref()));
        if a.compare.as_deref() == Some("last") && before.is_none() {
            println!("(no earlier run on {target_name} to compare with)");
        }
        if let Some(p) = &a.output {
            println!("fio's full output: {}", p.display());
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIO: &str = r#"note: both iodepth >= 1 and synchronous I/O engine are selected
{"fio version": "fio-3.36", "jobs": [
 {"jobname": "randread", "error": 0,
  "read": {"io_bytes": 92876800, "iops": 22675.32, "bw": 90701,
           "clat_ns": {"percentile": {"50.000000": 1105920, "99.000000": 2310144}}},
  "write": {"io_bytes": 0, "iops": 0.0, "bw": 0, "clat_ns": {}}},
 {"jobname": "write", "error": 0,
  "read": {"io_bytes": 0, "iops": 0.0, "bw": 0, "clat_ns": {}},
  "write": {"io_bytes": 6107090944, "iops": 5824.17, "bw": 5963956,
            "clat_ns": {"percentile": {"50.000000": 1335296, "99.000000": 1712128}}}}
]}"#;

    #[test]
    fn parses_fio_json() {
        let r = parse(FIO).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].test, "randread");
        assert_eq!(r[0].label, "random read 4K, QD32");
        assert_eq!(r[0].p50_us, Some(1105.92));
        assert!((r[1].mbps - 6107.09).abs() < 0.1, "{}", r[1].mbps);
        let t = table(&r, None);
        assert!(t.contains("random read 4K, QD32"), "{t}");
        assert!(t.contains("22.7k") && t.contains("1.1 ms"), "{t}");
        // A change column against an earlier run.
        let mut old = r.clone();
        old[0].iops = 20_000.0;
        old[1].mbps = 6107.09 * 2.0;
        let t = table(&r, Some(&old));
        assert!(
            t.contains("CHANGE") && t.contains("+13%") && t.contains("-50%"),
            "{t}"
        );
    }

    #[test]
    fn fio_arguments() {
        let dir = Target::Dir {
            path: "/srv/tank/".into(),
            fs: "xfs".into(),
            avail: 1 << 40,
        };
        let all: Vec<&Test> = TESTS.iter().collect();
        let v = fio_argv(&dir, &all, 30, Some("32G"), &["--numjobs=4".into()]);
        let s = v.join(" ");
        assert!(
            s.starts_with("fio --output-format=json --ioengine=libaio --time_based --runtime=30")
        );
        assert!(s.contains("--filename=/srv/tank/.bp-bench.tmp --direct=1 --size=32G --numjobs=4"));
        assert!(
            s.ends_with("--name=write --rw=write --bs=1M --iodepth=8 --stonewall"),
            "{s}"
        );
        assert_eq!(v.iter().filter(|a| *a == "--stonewall").count(), 4);
        // ZFS: no direct I/O. A disk read only: --readonly.
        let z = Target::Dir {
            path: "/tank".into(),
            fs: "zfs".into(),
            avail: 1 << 40,
        };
        assert!(fio_argv(&z, &all, 10, None, &[]).contains(&"--direct=0".to_string()));
        let reads: Vec<&Test> = TESTS.iter().filter(|t| !writes(t)).collect();
        let d = fio_argv(&Target::Disk("sdf".into()), &reads, 10, None, &[]);
        assert!(
            d.contains(&"--readonly".to_string()) && d.contains(&"--filename=/dev/sdf".to_string())
        );
        let d = fio_argv(&Target::Disk("sdf".into()), &all, 10, None, &[]);
        assert!(!d.contains(&"--readonly".to_string()));
    }
}
