//! `bp disk check`: run a SMART self-test and follow it to the end.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::host::Host;
use crate::smart::{self, Smart};
use crate::timeutil;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Short,
    Long,
    Conveyance,
}

impl Kind {
    pub fn arg(self) -> &'static str {
        match self {
            Kind::Short => "short",
            Kind::Long => "long",
            Kind::Conveyance => "conveyance",
        }
    }
}

pub struct Opts {
    pub kind: Kind,
    /// Start and return without following.
    pub no_wait: bool,
    /// Only show the current state.
    pub status: bool,
    /// Abort a running test.
    pub abort: bool,
    pub out: Option<std::path::PathBuf>,
    pub json: bool,
    /// Seconds between polls (tests set this to 0).
    pub poll: Option<u64>,
    /// Where to append history lines; None to skip.
    pub history: Option<std::path::PathBuf>,
}

/// Per-disk state while following.
struct Run {
    disk: String,
    started: Instant,
    expected_min: Option<u64>,
    percent: u8,
    done: bool,
    seen_running: bool,
    polls: u32,
    result: Option<Smart>,
    last_reported: i32,
}

/// Exit codes: 0 all passed, 2 a test failed, 3 a test could not run.
pub fn run(host: &dyn Host, disks: &[String], o: &Opts) -> Result<u8, String> {
    if o.abort {
        for d in disks {
            let r = host
                .run_root(&["smartctl", "-X", &format!("/dev/{d}")])
                .ok_or_else(no_smartctl(host))?;
            if !r.ok {
                return Err(format!(
                    "{d}: could not abort: {}",
                    first_line(&r.stdout, &r.stderr)
                ));
            }
            say(
                o,
                json!({"type": "aborted", "disk": d}),
                &format!("{d}: self-test aborted"),
            );
        }
        return Ok(0);
    }
    if !host.has("smartctl") {
        return Err(no_smartctl(host)());
    }

    let mut runs = vec![];
    let mut worst = 0u8;
    for d in disks {
        let s = smart::read(host, d);
        if let Some(why) = &s.unavailable {
            say(
                o,
                json!({"type": "error", "disk": d, "message": why}),
                &format!("{d}: SMART unavailable: {why}"),
            );
            worst = worst.max(3);
            continue;
        }
        if o.status {
            worst = worst.max(show_status(o, d, &s));
            continue;
        }
        let expected = match o.kind {
            Kind::Short | Kind::Conveyance => s.short_minutes,
            Kind::Long => s.long_minutes,
        };
        if let Some(p) = s.test_running {
            say(
                o,
                json!({"type": "following", "disk": d, "percent": p}),
                &format!("{d}: a self-test is already running ({p}% done); following it"),
            );
        } else {
            let r = host
                .run_root(&["smartctl", "-t", o.kind.arg(), &format!("/dev/{d}")])
                .ok_or_else(no_smartctl(host))?;
            if !r.ok && !r.stdout.contains("has begun") {
                let msg = first_line(&r.stdout, &r.stderr);
                say(
                    o,
                    json!({"type": "error", "disk": d, "message": msg}),
                    &format!("{d}: could not start the test: {msg}"),
                );
                worst = worst.max(3);
                continue;
            }
            let eta = expected
                .map(|m| format!(", about {}", minutes(m)))
                .unwrap_or_default();
            say(
                o,
                json!({"type": "started", "disk": d, "test": o.kind.arg(), "expected_minutes": expected}),
                &format!("{d}: {} self-test started{eta}", o.kind.arg()),
            );
        }
        runs.push(Run {
            disk: d.clone(),
            started: Instant::now(),
            expected_min: expected,
            percent: s.test_running.unwrap_or(0),
            done: false,
            seen_running: s.test_running.is_some(),
            polls: 0,
            result: None,
            last_reported: -10,
        });
    }
    if o.status || runs.is_empty() {
        return Ok(worst);
    }
    if o.no_wait {
        if !o.json {
            println!(
                "The test runs on the disk by itself. Look again with: bp disk check {} --status",
                disks.join(" ")
            );
        }
        return Ok(worst);
    }
    if !o.json {
        eprintln!(
            "(Ctrl-C stops watching; the test keeps running on the disk. `--abort` stops it.)"
        );
    }

    let tty = !o.json && std::io::stdout().is_terminal();
    let interval = o.poll.unwrap_or(if o.kind == Kind::Long { 30 } else { 5 });
    let mut drawn = 0usize;
    while runs.iter().any(|r| !r.done) {
        std::thread::sleep(Duration::from_secs(interval));
        for r in runs.iter_mut().filter(|r| !r.done) {
            let s = smart::read(host, &r.disk);
            r.polls += 1;
            match s.test_running {
                Some(p) => {
                    r.seen_running = true;
                    r.percent = p;
                }
                // Done once the disk stops reporting a running test. A short test can
                // finish before the first poll, so don't wait forever to see it run.
                None if r.seen_running || r.polls >= 2 => {
                    r.done = true;
                    r.percent = 100;
                    r.result = Some(s);
                }
                None => {}
            }
        }
        if tty {
            if drawn > 0 {
                print!("\x1b[{drawn}A");
            }
            for r in &runs {
                println!("\x1b[2K{}", progress_line(r));
            }
            drawn = runs.len();
            let _ = std::io::stdout().flush();
        } else {
            for r in runs.iter_mut() {
                let step = r.percent as i32 / 10 * 10;
                if step > r.last_reported || r.done && r.last_reported < 100 {
                    r.last_reported = if r.done { 100 } else { step };
                    say(
                        o,
                        json!({"type": "progress", "disk": r.disk, "percent": r.percent, "remaining_minutes": remaining(r)}),
                        &progress_line(r),
                    );
                }
            }
        }
    }

    let mut report = String::new();
    for r in &runs {
        let s = r.result.as_ref().unwrap();
        let (code, line, passed, status) = match &s.last_test {
            Some(t) if t.passed => (
                0,
                format!("{}: {} self-test passed ({})", r.disk, t.kind, t.status),
                true,
                t.status.clone(),
            ),
            Some(t) => (
                2,
                format!("{}: {} self-test FAILED: {}", r.disk, t.kind, t.status),
                false,
                t.status.clone(),
            ),
            None => (
                3,
                format!(
                    "{}: the test ended but the disk's log has no result",
                    r.disk
                ),
                false,
                "no result".into(),
            ),
        };
        worst = worst.max(code);
        say(
            o,
            json!({"type": "result", "disk": r.disk, "test": o.kind.arg(), "passed": passed, "status": status,
                      "minutes": r.started.elapsed().as_secs() / 60}),
            &line,
        );
        if let Some(h) = &o.history {
            let rec = json!({"time": timeutil::rfc3339(timeutil::now()), "kind": "disk-check", "disk": r.disk,
                             "test": o.kind.arg(), "passed": passed, "status": status});
            append_line(h, &rec.to_string());
        }
        if o.out.is_some() {
            let x = host
                .run_root(&["smartctl", "-x", &format!("/dev/{}", r.disk)])
                .map(|x| x.stdout)
                .unwrap_or_default();
            report.push_str(&format!("==== {line}\n\n{x}\n"));
        }
    }
    if let Some(p) = &o.out {
        std::fs::write(p, report).map_err(|e| format!("could not write {}: {e}", p.display()))?;
        if !o.json {
            println!("full report written to {}", p.display());
        }
    }
    Ok(worst)
}

fn show_status(o: &Opts, d: &str, s: &Smart) -> u8 {
    if let Some(p) = s.test_running {
        say(
            o,
            json!({"type": "status", "disk": d, "running": true, "percent": p}),
            &format!("{d}: self-test running, {p}% done"),
        );
        return 0;
    }
    match &s.last_test {
        Some(t) => {
            let when = t
                .hours_ago
                .map(|h| format!(", {h} hours ago"))
                .unwrap_or_default();
            say(
                o,
                json!({"type": "status", "disk": d, "running": false, "last": t}),
                &format!(
                    "{d}: last {} self-test {}{when}: {}",
                    t.kind,
                    if t.passed { "passed" } else { "FAILED" },
                    t.status
                ),
            );
            if t.passed { 0 } else { 2 }
        }
        None => {
            say(
                o,
                json!({"type": "status", "disk": d, "running": false, "last": null}),
                &format!("{d}: no self-test on record"),
            );
            0
        }
    }
}

fn progress_line(r: &Run) -> String {
    let width = 30usize;
    let filled = (r.percent as usize * width / 100).min(width);
    let left = match (r.done, remaining(r)) {
        (true, _) => "done".to_string(),
        (false, Some(m)) => format!("about {} left", minutes(m)),
        (false, None) => String::new(),
    };
    format!(
        "{:<8} [{}{}] {:>3}%  {left}",
        r.disk,
        "#".repeat(filled),
        ".".repeat(width - filled),
        r.percent
    )
}

/// Minutes left: from the disk's estimate, else from the progress so far.
fn remaining(r: &Run) -> Option<u64> {
    if r.done {
        return Some(0);
    }
    let elapsed = r.started.elapsed().as_secs() / 60;
    if r.percent >= 5 {
        let total = elapsed * 100 / r.percent as u64;
        return Some(total.saturating_sub(elapsed));
    }
    r.expected_min.map(|e| e.saturating_sub(elapsed))
}

fn minutes(m: u64) -> String {
    if m >= 60 {
        format!("{}h {}m", m / 60, m % 60)
    } else {
        format!("{m} min")
    }
}

fn say(o: &Opts, j: serde_json::Value, text: &str) {
    if o.json {
        println!("{j}");
    } else {
        println!("{text}");
    }
}

fn first_line(out: &str, err: &str) -> String {
    err.lines()
        .chain(out.lines())
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("smartctl ") && !l.starts_with("Copyright"))
        .unwrap_or("unknown error (needs root?)")
        .to_string()
}

fn no_smartctl(host: &dyn Host) -> impl Fn() -> String + '_ {
    move || crate::doctor::hint(host, "smartctl")
}

pub fn append_line(path: &std::path::Path, line: &str) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CmdOut;
    use std::cell::RefCell;

    /// A disk whose self-test runs for two polls, then passes.
    struct Fake {
        polls: RefCell<u32>,
        started: RefCell<bool>,
    }

    impl Host for Fake {
        fn run(&self, argv: &[&str]) -> Option<CmdOut> {
            let out = |s: &str| {
                Some(CmdOut {
                    ok: true,
                    stdout: s.into(),
                    stderr: String::new(),
                })
            };
            if argv.contains(&"-t") {
                *self.started.borrow_mut() = true;
                return out("Testing has begun.");
            }
            if argv.contains(&"-x") {
                return out("full report");
            }
            let mut n = self.polls.borrow_mut();
            let running = *self.started.borrow() && *n < 2;
            if *self.started.borrow() {
                *n += 1;
            }
            let status = if running {
                format!(
                    r#""status":{{"value":249,"remaining_percent":{}}},"#,
                    90 - *n * 40
                )
            } else {
                String::new()
            };
            let log = if *self.started.borrow() && !running {
                r#","ata_smart_self_test_log":{"standard":{"table":[{"type":{"string":"Short offline"},"status":{"string":"Completed without error","passed":true},"lifetime_hours":100}]}}"#
            } else {
                ""
            };
            out(&format!(
                r#"{{"smart_status":{{"passed":true}},"power_on_time":{{"hours":100}},"ata_smart_data":{{"self_test":{{{status}"polling_minutes":{{"short":1,"extended":60}}}}}}{log}}}"#
            ))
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

    fn opts(dir: &std::path::Path) -> Opts {
        Opts {
            kind: Kind::Short,
            no_wait: false,
            status: false,
            abort: false,
            out: Some(dir.join("report.txt")),
            json: true,
            poll: Some(0),
            history: Some(dir.join("history.jsonl")),
        }
    }

    #[test]
    fn follows_a_test_to_the_end() {
        let dir = std::env::temp_dir().join(format!("bp-dc-{}", std::process::id()));
        let h = Fake {
            polls: RefCell::new(0),
            started: RefCell::new(false),
        };
        let code = run(&h, &["sdx".into()], &opts(&dir)).unwrap();
        assert_eq!(code, 0);
        let hist = std::fs::read_to_string(dir.join("history.jsonl")).unwrap();
        assert!(hist.contains(r#""disk":"sdx""#) && hist.contains(r#""passed":true"#));
        assert!(
            std::fs::read_to_string(dir.join("report.txt"))
                .unwrap()
                .contains("full report")
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
