//! `bp disk burn-in`: the test for new disks before they hold data. SMART short
//! test, a full `badblocks -w` write test (erases the disk), SMART long test, then
//! the SMART error counters compared with before. Several disks run side by side.

use std::io::{IsTerminal, Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::json;

use super::Ctx;
use crate::ask::{self, Fill};
use crate::smart::{self, Smart};
use crate::timeutil;

#[derive(Args, Debug, Clone)]
#[command(after_help = "Examples:
  bp disk burn-in sdf sdg          both side by side; type their names to confirm
  bp disk burn-in sdf --quick      no long SMART test at the end (it reads the disk again)
  bp --yes disk burn-in sdf        no question (scripts)
A burn-in takes days on big disks (badblocks writes and reads it 4 times). Run it in
tmux or screen: Ctrl-C stops badblocks. Exit code: 0 passed, 2 failed, 3 could not run")]
pub struct BurnInArgs {
    /// Disks (left out: picked from the free disks); all of them are erased
    pub disks: Vec<String>,
    /// Skip the long SMART test at the end
    #[arg(long)]
    pub quick: bool,
}

/// SMART counters that must not grow during a burn-in.
pub fn grown(before: &Smart, after: &Smart) -> Vec<String> {
    let mut out = vec![];
    let mut cmp = |what: &str, b: Option<u64>, a: Option<u64>| {
        if let (Some(b), Some(a)) = (b, a) {
            if a > b {
                out.push(format!("{what} {b} -> {a}"));
            }
        }
    };
    cmp(
        "reallocated sectors",
        before.reallocated_sectors,
        after.reallocated_sectors,
    );
    cmp(
        "pending sectors",
        before.pending_sectors,
        after.pending_sectors,
    );
    cmp(
        "offline uncorrectable",
        before.offline_uncorrectable,
        after.offline_uncorrectable,
    );
    cmp("media errors", before.media_errors, after.media_errors);
    out
}

/// badblocks counts blocks in 32 bits: the smallest block size from 4 KiB up that
/// covers the disk.
pub fn block_size(bytes: u64) -> u64 {
    let mut bs = 4096u64;
    while bytes / bs >= u32::MAX as u64 {
        bs *= 2;
    }
    bs
}

/// What badblocks says while it runs.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct BbState {
    /// 1-4: which of the four patterns.
    pub pattern: u32,
    pub reading: bool,
    pub percent: f64,
    /// Bad blocks found so far (the read errors of the `(r/w/c errors)` counter summed).
    pub errors: u64,
    /// From "Pass completed, N bad blocks found."
    pub bad: Option<u64>,
}

/// Fold a chunk of badblocks' `-s` output (which redraws with backspaces) into the
/// state.
pub fn bb_feed(st: &mut BbState, chunk: &str) {
    for part in chunk.split(['\u{8}', '\r', '\n']) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if p.starts_with("Testing with pattern") {
            st.pattern += 1;
            st.reading = false;
        }
        if p.starts_with("Reading and comparing") {
            st.reading = true;
        }
        if let Some(i) = p.find("% done") {
            let num = p[..i].rsplit([' ', ':']).next().unwrap_or("");
            if let Ok(v) = num.parse::<f64>() {
                st.percent = v;
            }
        }
        // "(0/0/3 errors)": read/write/corruption.
        if let (Some(a), Some(b)) = (p.rfind('('), p.rfind(" errors)")) {
            if a < b {
                st.errors = p[a + 1..b]
                    .split('/')
                    .filter_map(|n| n.parse::<u64>().ok())
                    .sum();
            }
        }
        if let Some(rest) = p.strip_prefix("Pass completed, ") {
            st.bad = rest.split_whitespace().next().and_then(|n| n.parse().ok());
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Stage {
    Short { started: Instant, seen: bool },
    Badblocks,
    Long { started: Instant, seen: bool },
    Done,
}

struct Run {
    disk: String,
    smart: bool,
    before: Smart,
    stage: Stage,
    bb: Arc<Mutex<BbState>>,
    child: Option<std::process::Child>,
    test_pct: u8,
    problems: Vec<String>,
    notes: Vec<String>,
    shown: String,
    started: Instant,
}

impl Run {
    /// Changes when the stage does, or every 10%.
    fn key(&self) -> String {
        match &self.stage {
            Stage::Short { .. } => format!("short {}", self.test_pct / 10),
            Stage::Long { .. } => format!("long {}", self.test_pct / 10),
            Stage::Badblocks => {
                let b = self.bb.lock().unwrap();
                format!(
                    "bb {} {} {}",
                    b.pattern,
                    b.reading,
                    (b.percent / 10.0) as u32
                )
            }
            Stage::Done => "done".into(),
        }
    }

    fn line(&self) -> String {
        let what = match &self.stage {
            Stage::Short { .. } => format!("SMART short test {}%", self.test_pct),
            Stage::Long { .. } => format!("SMART long test {}%", self.test_pct),
            Stage::Badblocks => {
                let b = self.bb.lock().unwrap().clone();
                format!(
                    "badblocks pattern {}/4 {} {:.0}%{}",
                    b.pattern.max(1),
                    if b.reading { "read" } else { "write" },
                    b.percent,
                    if b.errors > 0 {
                        format!(", {} errors", b.errors)
                    } else {
                        String::new()
                    }
                )
            }
            Stage::Done if self.problems.is_empty() => "passed".into(),
            Stage::Done => format!("FAILED: {}", self.problems.join("; ")),
        };
        format!(
            "{}: {what}  ({})",
            self.disk,
            elapsed(self.started.elapsed())
        )
    }
}

fn elapsed(d: Duration) -> String {
    let m = d.as_secs() / 60;
    if m >= 60 {
        format!("{}h{:02}m", m / 60, m % 60)
    } else {
        format!("{m}m")
    }
}

fn start_test(c: &Ctx, disk: &str, kind: &str) -> Result<(), String> {
    let o = c
        .host
        .run_root(&["smartctl", "-t", kind, &format!("/dev/{disk}")])
        .ok_or_else(|| crate::doctor::hint(c.host, "smartctl"))?;
    if o.ok || o.stdout.contains("has begun") {
        Ok(())
    } else {
        Err(format!("could not start the SMART {kind} test"))
    }
}

fn start_badblocks(c: &Ctx, r: &mut Run, size: u64) -> Result<(), String> {
    let bs = block_size(size).to_string();
    let dev = format!("/dev/{}", r.disk);
    let mut child = c
        .host
        .spawn_root(&["badblocks", "-wsv", "-b", &bs, "-c", "1024", &dev])
        .ok_or_else(|| crate::doctor::hint(c.host, "badblocks"))?;
    let mut err = child.stderr.take().ok_or("no stderr from badblocks")?;
    let st = r.bb.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = err.read(&mut buf) {
            if n == 0 {
                break;
            }
            bb_feed(&mut st.lock().unwrap(), &String::from_utf8_lossy(&buf[..n]));
        }
    });
    r.child = Some(child);
    Ok(())
}

/// Advance one disk; true when it changed stage.
fn step(c: &Ctx, r: &mut Run, quick: bool, size: u64) -> bool {
    let next_after_test = |r: &mut Run, s: &Smart, kind: &str| match &s.last_test {
        Some(t) if t.passed => {}
        Some(t) => r
            .problems
            .push(format!("SMART {kind} test failed: {}", t.status)),
        None => r
            .notes
            .push(format!("SMART {kind} test: no result in the log")),
    };
    match r.stage.clone() {
        Stage::Short { started, seen } | Stage::Long { started, seen } => {
            let long = matches!(r.stage, Stage::Long { .. });
            let s = smart::read(c.host, &r.disk);
            match s.test_running {
                Some(p) => {
                    r.test_pct = p;
                    r.stage = if long {
                        Stage::Long {
                            started,
                            seen: true,
                        }
                    } else {
                        Stage::Short {
                            started,
                            seen: true,
                        }
                    };
                    false
                }
                // A short test can end before the first look.
                None if seen || started.elapsed() > Duration::from_secs(20) => {
                    next_after_test(r, &s, if long { "long" } else { "short" });
                    if long || !r.problems.is_empty() {
                        finish(c, r);
                    } else if let Err(e) = start_badblocks(c, r, size) {
                        r.problems.push(e);
                        finish(c, r);
                    } else {
                        r.stage = Stage::Badblocks;
                    }
                    true
                }
                None => false,
            }
        }
        Stage::Badblocks => {
            let Some(child) = r.child.as_mut() else {
                return false;
            };
            match child.try_wait() {
                Ok(None) => false,
                Ok(Some(status)) => {
                    // Give the reader a moment for the last lines.
                    std::thread::sleep(Duration::from_millis(200));
                    r.child = None;
                    let b = r.bb.lock().unwrap().clone();
                    let bad = b.bad.unwrap_or(b.errors);
                    if !status.success() {
                        r.problems.push(format!("badblocks stopped ({status})"));
                    } else if bad > 0 {
                        r.problems.push(format!("badblocks found {bad} bad blocks"));
                    }
                    if !r.problems.is_empty() || !r.smart || quick {
                        finish(c, r);
                    } else if start_test(c, &r.disk, "long").is_ok() {
                        r.stage = Stage::Long {
                            started: Instant::now(),
                            seen: false,
                        };
                        r.test_pct = 0;
                    } else {
                        r.notes.push("could not start the SMART long test".into());
                        finish(c, r);
                    }
                    true
                }
                Err(e) => {
                    r.problems.push(format!("badblocks: {e}"));
                    finish(c, r);
                    true
                }
            }
        }
        Stage::Done => false,
    }
}

fn finish(c: &Ctx, r: &mut Run) {
    if r.smart {
        let after = smart::read(c.host, &r.disk);
        r.problems.extend(grown(&r.before, &after));
        if after.passed == Some(false) {
            r.problems.push("SMART overall health: FAILED".into());
        }
    }
    r.stage = Stage::Done;
}

/// `bp disk burn-in`.
pub fn run(c: &Ctx, a: &BurnInArgs) -> Result<u8, String> {
    if !c.host.has("badblocks") {
        return Err(crate::doctor::hint(c.host, "badblocks"));
    }
    let m = c.machine();
    let mut f = Fill::new(c);
    let disks = f.pick_many(
        &a.disks,
        "disk",
        "free disks (all are erased)",
        ask::free_disks(&m),
        1,
    )?;
    f.done();
    let mut devs = vec![];
    for d in &disks {
        let dev = crate::safety::resolve(&m, c.host, d)?;
        if !matches!(dev.typ.as_str(), "disk" | "loop") {
            return Err(format!("{d} is a {}; burn-in takes whole disks", dev.typ));
        }
        if let Some(why) = crate::safety::system_use(&m, &dev.kname) {
            return Err(format!("{d} is this box's system disk ({why})"));
        }
        let uses = crate::safety::active_uses(&m, &dev.kname);
        if !uses.is_empty() {
            return Err(format!(
                "{d} is in use ({}); burn-in erases it. Free it first: bp disk wipe {d}",
                uses.join(", ")
            ));
        }
        devs.push(dev);
    }
    let names: Vec<String> = devs.iter().map(|d| d.kname.clone()).collect();
    let smart_ok = c.host.has("smartctl");
    if c.exec.dry_run {
        for d in &devs {
            println!("burn-in {} ({}):", d.kname, crate::render::size(d.size));
            if smart_ok {
                println!(
                    "  $ smartctl -t short /dev/{}   (followed to the end)",
                    d.kname
                );
            }
            println!(
                "  $ badblocks -wsv -b {} -c 1024 /dev/{}   (erases it: 4 patterns, each written and read back)",
                block_size(d.size),
                d.kname
            );
            if smart_ok && !a.quick {
                println!(
                    "  $ smartctl -t long /dev/{}   (followed to the end)",
                    d.kname
                );
            }
            println!("  then: SMART error counters compared with before");
        }
        return Ok(0);
    }
    if !c.exec.yes {
        let word = names.join(" ");
        if !ask::can_ask(c) {
            return Err(format!(
                "burn-in erases everything on {word}; add --yes to confirm (or --dry-run to preview)"
            ));
        }
        eprint!("Burn-in erases everything on {word}. Type {word} to continue: ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if line.split_whitespace().collect::<Vec<_>>().join(" ") != word {
            return Err("not confirmed; nothing changed".into());
        }
    }

    let mut runs = vec![];
    for d in &devs {
        let before = if smart_ok {
            smart::read(c.host, &d.kname)
        } else {
            Smart::default()
        };
        let smart = smart_ok && before.unavailable.is_none();
        let mut r = Run {
            disk: d.kname.clone(),
            smart,
            before,
            stage: Stage::Badblocks,
            bb: Arc::default(),
            child: None,
            test_pct: 0,
            problems: vec![],
            notes: vec![],
            shown: String::new(),
            started: Instant::now(),
        };
        if !smart {
            r.notes.push("no SMART here: badblocks only".into());
        }
        if r.before.passed == Some(false) {
            r.problems
                .push("SMART overall health is FAILED already".into());
            r.stage = Stage::Done;
        } else if smart && start_test(c, &r.disk, "short").is_ok() {
            r.stage = Stage::Short {
                started: Instant::now(),
                seen: false,
            };
        } else if let Err(e) = start_badblocks(c, &mut r, d.size) {
            r.problems.push(e);
            r.stage = Stage::Done;
        }
        runs.push(r);
    }
    if !c.json() {
        eprintln!("(Ctrl-C stops badblocks; a SMART test keeps running on the disk.)");
    }
    let tty = !c.json() && std::io::stdout().is_terminal();
    let poll = std::env::var("BP_POLL_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let mut drawn = 0usize;
    loop {
        for (r, d) in runs.iter_mut().zip(&devs) {
            step(c, r, a.quick, d.size);
        }
        if tty {
            if drawn > 0 {
                print!("\x1b[{drawn}A");
            }
            for r in &runs {
                println!("\x1b[2K{}", r.line());
            }
            drawn = runs.len();
            let _ = std::io::stdout().flush();
        } else {
            for r in runs.iter_mut() {
                // A line when the stage changes or every 10%.
                let key = r.key();
                let line = r.line();
                if key != r.shown {
                    r.shown = key;
                    if c.json() {
                        println!(
                            "{}",
                            json!({"type": "progress", "disk": r.disk, "status": line})
                        );
                    } else {
                        println!("{line}");
                    }
                }
            }
        }
        if runs.iter().all(|r| r.stage == Stage::Done) {
            break;
        }
        std::thread::sleep(Duration::from_secs(poll));
    }

    let mut worst = 0u8;
    for r in &runs {
        let passed = r.problems.is_empty();
        worst = worst.max(if passed { 0 } else { 2 });
        let rec = json!({"time": timeutil::rfc3339(timeutil::now()), "kind": "burn-in", "disk": r.disk,
                         "passed": passed, "problems": r.problems, "notes": r.notes,
                         "hours": r.started.elapsed().as_secs_f64() / 3600.0});
        crate::disk_check::append_line(std::path::Path::new(crate::HISTORY), &rec.to_string());
        if c.json() {
            let mut out = rec.clone();
            out["type"] = json!("result");
            println!("{out}");
        } else {
            for n in &r.notes {
                println!("  note: {n}");
            }
        }
    }
    Ok(worst)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badblocks_progress() {
        let mut st = BbState::default();
        bb_feed(
            &mut st,
            "Checking for bad blocks in read-write mode\nFrom block 0 to 8191\nTesting with pattern 0xaa:   1.23% done, 0:01 elapsed. (0/0/0 errors)\u{8}\u{8}\u{8}",
        );
        assert_eq!((st.pattern, st.reading), (1, false));
        assert_eq!(st.percent, 1.23);
        bb_feed(
            &mut st,
            "done                                                 \nReading and comparing:  45.60% done, 0:09 elapsed. (0/0/2 errors)",
        );
        assert!(st.reading && st.percent == 45.6 && st.errors == 2);
        bb_feed(
            &mut st,
            "Testing with pattern 0x55: done\nPass completed, 2 bad blocks found. (0/0/2 errors)\n",
        );
        assert_eq!(st.pattern, 2);
        assert_eq!(st.bad, Some(2));
    }

    #[test]
    fn block_size_and_counters() {
        assert_eq!(block_size(4 << 40), 4096);
        assert_eq!(block_size(20 << 40), 8192);
        let before = Smart {
            reallocated_sectors: Some(0),
            pending_sectors: Some(0),
            ..Default::default()
        };
        let after = Smart {
            reallocated_sectors: Some(8),
            pending_sectors: Some(0),
            ..Default::default()
        };
        assert_eq!(grown(&before, &after), ["reallocated sectors 0 -> 8"]);
        assert!(grown(&before, &before).is_empty());
    }
}
