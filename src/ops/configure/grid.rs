//! The main screen's content: every array as a block of rows, its disks on the left
//! and its volumes on the right (with how many snapshots and jobs each has), then the
//! spare disks. Each block knows what is wrong with it (problems now, and warnings
//! about what is missing or overdue) so the screen can color the cell at fault and the
//! Details box can say it in words, with the fix.

use super::tree::{ArrayView, DiskView, Home, Item, SchedView, SnapRow, VolView};
use crate::model::{Backend, Health};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Level {
    #[default]
    Fine,
    Warn,
    Problem,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Col {
    Array,
    Disk,
    Vol,
    Snaps,
    Jobs,
}

pub const COLS: [Col; 5] = [Col::Array, Col::Disk, Col::Vol, Col::Snaps, Col::Jobs];

/// Where a block comes from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Src {
    /// `Home::arrays[i]`.
    Array(usize),
    /// `Home::disks[i]`: a disk outside any array with filesystems on it.
    Disk(usize),
    /// The blank disks and the other disks no array uses (one block).
    Spare,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub level: Level,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct VolRow {
    pub v: VolView,
    /// No volume: the row stands for the array's jobs (an md array with nothing on it).
    pub placeholder: bool,
    /// Its snapshots (None: it can't have any), as rows of `ArrayView::snaps`.
    pub snaps: Option<Vec<SnapRow>>,
    /// The snapshot heading (its actions: take one now, prune).
    pub snap_head: Option<SnapRow>,
    /// Space its snapshots hold together, when known.
    pub snap_total: Option<u64>,
    pub jobs: Vec<SchedView>,
    pub jobs_level: Level,
}

#[derive(Debug, Clone)]
pub struct Blk {
    pub src: Src,
    pub name: String,
    /// Under the name: the kind in words, then the state.
    pub sub: Vec<String>,
    pub disks: Vec<DiskView>,
    pub vols: Vec<VolRow>,
    pub level: Level,
    /// Problems and warnings, worst first, each with what to do.
    pub notes: Vec<Note>,
}

impl Blk {
    pub fn height(&self) -> usize {
        self.disks.len().max(self.vols.len()).max(1)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Grid {
    pub blocks: Vec<Blk>,
    /// Each screen row: (block, row within the block).
    pub rows: Vec<(usize, usize)>,
}

/// A job's interval in seconds, when `when` says it plainly.
fn interval(when: &str) -> Option<i64> {
    let w = when.trim().to_lowercase();
    Some(match w.as_str() {
        "minutely" => 60,
        "hourly" => 3600,
        "daily" => 86_400,
        "weekly" => 7 * 86_400,
        "monthly" => 31 * 86_400,
        "quarterly" => 92 * 86_400,
        "yearly" | "annually" => 366 * 86_400,
        // `*-*-* 03:00`: every day; `Sun 05:00`: every week.
        _ if w.starts_with("*-*-*") => 86_400,
        _ if ["mon", "tue", "wed", "thu", "fri", "sat", "sun"]
            .iter()
            .any(|d| w.starts_with(d)) =>
        {
            7 * 86_400
        }
        _ => return None,
    })
}

/// Whether job `s` of array `a` covers volume `v` (the array-wide ones cover all).
fn covers(a: &ArrayView, s: &SchedView, v: &VolView) -> bool {
    match s.task.as_str() {
        "snapshot" => {
            let t = s.target.as_str();
            !t.is_empty()
                && (t == v.full
                    || (v.mount.starts_with('/') && t == v.mount)
                    || (v.own && (t == a.name || Some(t) == a.info.mount.as_deref())))
        }
        _ => true,
    }
}

/// The snapshot rows of one target in `ArrayView::snaps`: its heading, its snapshots.
fn snaps_of(a: &ArrayView, v: &VolView) -> Option<(SnapRow, Vec<SnapRow>)> {
    let target_is = |t: &str| {
        t == v.full
            || (v.mount.starts_with('/') && t == v.mount)
            || (v.own && Some(t) == a.info.mount.as_deref())
    };
    let i = a
        .snaps
        .iter()
        .position(|r| r.heading && target_is(&r.name))?;
    let rows = a.snaps[i + 1..]
        .iter()
        .take_while(|r| !r.heading)
        .cloned()
        .collect();
    Some((a.snaps[i].clone(), rows))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "12 disks: 11 ok, 1 faulty".
pub fn disk_count(disks: &[DiskView]) -> String {
    let mut states: Vec<(String, usize)> = vec![];
    for d in disks {
        let s = if d.bad {
            d.state.to_lowercase()
        } else {
            "ok".to_string()
        };
        match states.iter_mut().find(|(x, _)| *x == s) {
            Some(e) => e.1 += 1,
            None => states.push((s, 1)),
        }
    }
    let head = plural(disks.len(), "disk", "disks");
    if states.len() == 1 && states[0].0 == "ok" {
        return format!("{head}, all ok");
    }
    let parts: Vec<String> = states.iter().map(|(s, n)| format!("{n} {s}")).collect();
    format!("{head}: {}", parts.join(", "))
}

/// What is wrong with an array, worst first, and how bad each part of it is.
fn judge(a: &ArrayView, vols: &mut [VolRow], now: i64) -> Vec<Note> {
    let mut notes = vec![];
    let i = &a.info;
    let n = a.name.as_str();
    if !matches!(i.health, Health::Ok | Health::Unknown) {
        let why = if i.problems.is_empty() {
            i.health.as_str().to_string()
        } else {
            i.problems.join("; ")
        };
        let fix = if i.rebuild.is_some() {
            "It is rebuilding now".to_string()
        } else {
            "Enter on the array: Repair".to_string()
        };
        notes.push(Note {
            level: Level::Problem,
            text: format!("{n} is {}: {why}. {fix}.", i.health.as_str()),
        });
    }
    if let Some(e) = i.scrub_errors.filter(|e| *e > 0) {
        notes.push(Note {
            level: Level::Problem,
            text: format!("the last scrub found {e} error(s); see bp check {n}"),
        });
    }
    if let (Some(s), Some(u)) = (i.size, i.used) {
        if let Some(pct) = (u * 100).checked_div(s) {
            if pct >= 95 && !i.backends.contains(&Backend::Lvm) {
                notes.push(Note {
                    level: Level::Problem,
                    text: format!("{n} is {pct}% full: writes will start failing"),
                });
            } else if pct >= 85 && !i.backends.contains(&Backend::Lvm) {
                notes.push(Note {
                    level: Level::Warn,
                    text: format!("{n} is {pct}% full"),
                });
            }
        }
    }
    // Jobs: failed last runs, overdue ones, recommended ones that are missing.
    let mut failed: Vec<&SchedView> = vec![];
    let mut found: Vec<&SchedView> = vec![];
    let mut overdue: Vec<&SchedView> = vec![];
    for s in &a.scheds {
        if crate::ops::schedule::found_something(&s.result) {
            found.push(s);
        } else if !s.result.is_empty() && s.result != "success" {
            failed.push(s);
        } else if let (Some(last), Some(every)) = (s.last, interval(&s.when)) {
            if now - last > 2 * every + 3600 {
                overdue.push(s);
            }
        }
    }
    for s in &failed {
        notes.push(Note {
            level: Level::Problem,
            text: format!(
                "job {} couldn't run last time ({}); Enter on JOBS, Run now shows why",
                s.id, s.result
            ),
        });
    }
    for s in &found {
        notes.push(Note {
            level: Level::Warn,
            text: format!(
                "job {} ran and {}; bp {} shows them",
                s.id,
                s.result,
                if s.task == "scrub" { "scrub" } else { "check" }
            ),
        });
    }
    for s in &overdue {
        notes.push(Note {
            level: Level::Warn,
            text: format!(
                "job {} ({}) last ran {}",
                s.id,
                s.when,
                crate::timeutil::ago(now - s.last.unwrap_or(now))
            ),
        });
    }
    let has = |task: &str| {
        a.scheds
            .iter()
            .any(|s| s.task == task && (s.target.is_empty() || s.target == "all" || s.target == n))
    };
    let mut missing = vec![];
    let pooled = i.backends.contains(&Backend::Snapraid);
    let redundant = !i.layout.starts_with("single") && a.disks.len() > 1;
    if pooled {
        if !has("snapraid-sync") && !has("snapraid-scrub") {
            missing.push(("sync", "parity is only as new as the last sync"));
        }
        if !has("snapraid-scrub") {
            missing.push((
                "scrub",
                "a scrub finds silent damage while parity can still fix it",
            ));
        }
    } else if i.scrubs && redundant && !has("scrub") {
        missing.push((
            "scrub",
            "a scrub finds bad copies and repairs them from the good one; without it they are found only when read",
        ));
    }
    if !has("check") {
        missing.push((
            "check",
            "a daily check notices failing disks and full arrays",
        ));
    }
    if let Some(t) = i.last_sync_time.filter(|t| now - t > 7 * 86_400) {
        notes.push(Note {
            level: Level::Warn,
            text: format!(
                "SnapRAID last synced {}: files changed since then can't be recovered",
                crate::timeutil::ago(now - t)
            ),
        });
    }
    for (task, why) in &missing {
        notes.push(Note {
            level: Level::Warn,
            text: format!("no {task} job for {n}: {why}. Ctrl+N on JOBS adds it."),
        });
    }
    let jobs_level = if !failed.is_empty() {
        Level::Problem
    } else if !missing.is_empty() || !overdue.is_empty() || !found.is_empty() {
        Level::Warn
    } else {
        Level::Fine
    };
    for v in vols.iter_mut() {
        let own_failed = v.jobs.iter().any(|s| failed.iter().any(|f| f.id == s.id));
        let own_late = v
            .jobs
            .iter()
            .any(|s| overdue.iter().chain(&found).any(|f| f.id == s.id));
        v.jobs_level = if own_failed {
            Level::Problem
        } else if !missing.is_empty() || own_late {
            Level::Warn.max(if failed.is_empty() {
                Level::Fine
            } else {
                Level::Warn
            })
        } else if jobs_level == Level::Problem {
            Level::Warn
        } else {
            Level::Fine
        };
    }
    notes.sort_by_key(|n| std::cmp::Reverse(n.level));
    notes
}

fn array_block(i: usize, a: &ArrayView, h: &Home) -> Blk {
    let mut vols: Vec<VolRow> = a
        .vols
        .iter()
        .map(|v| {
            let s = snaps_of(a, v).or_else(|| {
                // Nothing taken yet: still a target when bp can snapshot it.
                let (b, t) = match v.kind.as_str() {
                    "dataset" | "zvol" => ("zfs", v.full.clone()),
                    _ if v.fs.contains("btrfs") && v.mount.starts_with('/') => {
                        ("btrfs", v.mount.clone())
                    }
                    _ => return None,
                };
                let label = format!("Take a snapshot of {t}");
                Some((
                    SnapRow {
                        heading: true,
                        name: t.clone(),
                        actions: vec![(
                            'c',
                            "Take a Snapshot".to_string(),
                            super::tree::Act::Run(
                                label,
                                vec![super::tree::argv(&["snapshot", "create", b, &t])],
                            ),
                        )],
                        ..Default::default()
                    },
                    vec![],
                ))
            });
            let total = match &s {
                Some((head, rows)) => h.snap_totals.get(&head.name).copied().or_else(|| {
                    let known: Vec<u64> = rows.iter().filter_map(|r| r.bytes).collect();
                    (!known.is_empty() && known.len() == rows.len()).then(|| known.iter().sum())
                }),
                None => None,
            };
            VolRow {
                v: v.clone(),
                placeholder: false,
                snap_total: total,
                snap_head: s.as_ref().map(|x| x.0.clone()),
                snaps: s.map(|x| x.1),
                jobs: a
                    .scheds
                    .iter()
                    .filter(|s| covers(a, s, v))
                    .cloned()
                    .collect(),
                jobs_level: Level::Fine,
            }
        })
        .collect();
    if vols.is_empty() {
        vols.push(VolRow {
            placeholder: true,
            jobs: a.scheds.clone(),
            ..Default::default()
        });
    }
    let mut notes = judge(a, &mut vols, h.now);
    let bad: Vec<String> = a
        .disks
        .iter()
        .filter(|d| d.bad)
        .map(|d| format!("{} is {}", d.name, d.state.to_lowercase()))
        .collect();
    if !bad.is_empty() && notes.iter().all(|n| n.level != Level::Problem) {
        notes.insert(
            0,
            Note {
                level: Level::Problem,
                text: format!("{}. Enter on the disk: Replace", bad.join(", ")),
            },
        );
    }
    let level = notes.iter().map(|n| n.level).max().unwrap_or_default();
    let mut sub = vec![a.head[0].clone()];
    let state = match (&a.info.rebuild, a.info.health) {
        (Some(r), _) => r.clone(),
        (None, Health::Ok) => String::new(),
        (None, hl) => hl.as_str().to_uppercase(),
    };
    if !state.is_empty() {
        sub.push(state);
    }
    Blk {
        src: Src::Array(i),
        name: a.name.clone(),
        sub,
        disks: a.disks.clone(),
        vols,
        level,
        notes,
    }
}

pub fn build(h: &Home) -> Grid {
    let mut g = Grid::default();
    for (i, a) in h.arrays.iter().enumerate() {
        g.blocks.push(array_block(i, a, h));
    }
    // Disks outside arrays with filesystems: a block each, the filesystems as volumes.
    for (i, d) in h.disks.iter().enumerate() {
        if d.vols.is_empty() {
            continue;
        }
        g.blocks.push(Blk {
            src: Src::Disk(i),
            name: d.name.clone(),
            sub: vec!["not in an array".into()],
            disks: d.disks.clone(),
            vols: d
                .vols
                .iter()
                .map(|v| VolRow {
                    v: v.clone(),
                    ..Default::default()
                })
                .collect(),
            level: Level::Fine,
            notes: vec![],
        });
    }
    let mut spare: Vec<DiskView> = h.free.clone();
    spare.extend(
        h.disks
            .iter()
            .filter(|d| d.vols.is_empty())
            .flat_map(|d| d.disks.iter().cloned()),
    );
    if !spare.is_empty() || !h.global.is_empty() {
        g.blocks.push(Blk {
            src: Src::Spare,
            name: "spare".into(),
            sub: if spare.is_empty() {
                vec!["no free disks".into()]
            } else {
                vec![]
            },
            disks: spare,
            vols: vec![],
            level: Level::Fine,
            notes: vec![],
        });
    }
    for (b, blk) in g.blocks.iter().enumerate() {
        for r in 0..blk.height() {
            g.rows.push((b, r));
        }
    }
    g
}

impl Grid {
    /// Whether the cell exists: every row has the array cell (it stands for the
    /// block); disks and volumes only where the block has that many.
    pub fn has(&self, row: usize, col: Col) -> bool {
        let Some(&(b, r)) = self.rows.get(row) else {
            return false;
        };
        let blk = &self.blocks[b];
        match col {
            Col::Array => r == 0,
            Col::Disk => r < blk.disks.len(),
            Col::Vol | Col::Snaps | Col::Jobs => r < blk.vols.len(),
        }
    }

    /// The next row up (-1) or down (1) that has this column's cell.
    pub fn step(&self, row: usize, col: Col, dir: i32) -> Option<usize> {
        let mut r = row as i64;
        loop {
            r += dir as i64;
            if r < 0 || r as usize >= self.rows.len() {
                return None;
            }
            if self.has(r as usize, col) {
                return Some(r as usize);
            }
        }
    }

    /// The cell nearest to `row` in column `col`, in the same block (None: the block
    /// has no such cell).
    pub fn nearest(&self, row: usize, col: Col) -> Option<usize> {
        let (b, _) = *self.rows.get(row)?;
        let mut best: Option<usize> = None;
        for (i, &(bb, _)) in self.rows.iter().enumerate() {
            if bb == b && self.has(i, col) {
                let d = (i as i64 - row as i64).abs();
                if best.is_none_or(|x| (x as i64 - row as i64).abs() > d) {
                    best = Some(i);
                }
            }
        }
        best
    }

    /// The first row of block `b`.
    pub fn first_row(&self, b: usize) -> usize {
        self.rows.iter().position(|&(bb, _)| bb == b).unwrap_or(0)
    }

    pub fn counts(&self) -> (usize, usize) {
        let mut p = 0;
        let mut w = 0;
        for b in &self.blocks {
            for n in &b.notes {
                match n.level {
                    Level::Problem => p += 1,
                    Level::Warn => w += 1,
                    Level::Fine => {}
                }
            }
        }
        (p, w)
    }
}

/// The left part of the bottom line: `✗ 1 problem · ! 2 warnings`, or all well.
pub fn summary(g: &Grid) -> String {
    let (p, w) = g.counts();
    let mut parts = vec![];
    if p > 0 {
        parts.push(format!("✗ {}", plural(p, "problem", "problems")));
    }
    if w > 0 {
        parts.push(format!("! {}", plural(w, "warning", "warnings")));
    }
    if parts.is_empty() {
        let n = g
            .blocks
            .iter()
            .filter(|b| matches!(b.src, Src::Array(_)))
            .count();
        return match n {
            0 => "no arrays yet: Ctrl+N on a spare disk starts one".into(),
            _ => "all healthy".into(),
        };
    }
    parts.join(" · ")
}

/// A job's line in the jobs list and the Details box: when it runs next, how the last
/// run went.
pub fn when_next(s: &SchedView, now: i64) -> String {
    match s.next {
        Some(t) if t >= now => format!("in {}", crate::timeutil::span(t - now)),
        Some(_) => "due now".into(),
        None => "-".into(),
    }
}

pub fn last_run(s: &SchedView, now: i64) -> String {
    if let Some(t) = s.running {
        return match &s.progress {
            Some(p) => format!("running {p}"),
            None if t > 0 => format!("running, {}", crate::timeutil::span((now - t).max(0))),
            None => "running".into(),
        };
    }
    match (s.last, s.result.as_str()) {
        (None, _) => "never ran".into(),
        (Some(t), "success" | "") => format!("ok, {}", crate::timeutil::ago(now - t)),
        (Some(t), r) if crate::ops::schedule::found_something(r) => {
            format!("{r}, {}", crate::timeutil::ago(now - t))
        }
        (Some(t), r) => format!("FAILED ({r}), {}", crate::timeutil::ago(now - t)),
    }
}

/// What the Details box says about the focused cell: a title line, then lines with
/// their level (warnings and problems first).
pub fn details(g: &Grid, h: &Home, row: usize, col: Col) -> (String, Vec<(Level, String)>) {
    let Some(&(b, r)) = g.rows.get(row) else {
        return (String::new(), vec![]);
    };
    let blk = &g.blocks[b];
    let arr = match blk.src {
        Src::Array(i) => h.arrays.get(i),
        _ => None,
    };
    let mut lines: Vec<(Level, String)> = blk
        .notes
        .iter()
        .map(|n| (n.level, mark(n.level, &n.text)))
        .collect();
    let fine = |s: String| (Level::Fine, s);
    let title;
    match col {
        Col::Array => {
            let a_head = arr.map(|a| a.head[1].clone()).unwrap_or_default();
            title = match arr {
                Some(a) => format!("{} · {}", blk.name, a.head[0]),
                None => format!("{} · {}", blk.name, blk.sub.join(" · ")),
            };
            // The disk count comes on its own line, with the disks' states.
            let a_head = match a_head.split_once(" · ") {
                Some((first, rest)) if first.ends_with(" disks") || first.ends_with(" disk") => {
                    rest.to_string()
                }
                _ => a_head,
            };
            if !a_head.is_empty() {
                lines.push(fine(a_head));
            }
            if !blk.disks.is_empty() {
                lines.push(fine(disk_count(&blk.disks)));
            }
            if let Some(a) = arr {
                let v = blk.vols.iter().filter(|v| !v.placeholder).count();
                let mut l = vec![plural(v, "volume", "volumes")];
                if let Some(t) = a.info.last_scrub_time {
                    l.push(format!("last scrub {}", crate::timeutil::ago(h.now - t)));
                }
                l.push(jobs_line(&a.scheds, h.now));
                lines.push(fine(l.join(" · ")));
            } else if blk.src == Src::Spare {
                lines.push(fine(
                    "Ctrl+N: a new array from free disks · Enter: import, unlock, ...".into(),
                ));
            }
        }
        Col::Disk => {
            let d = &blk.disks[r.min(blk.disks.len().saturating_sub(1))];
            let place = match arr {
                Some(a) => format!("disk in {} ({})", blk.name, a.head[0]),
                None if d.blank => "spare disk, blank".to_string(),
                None => format!("disk no array uses: {}", d.state),
            };
            title = format!(
                "{} · {place}{}",
                d.name,
                if d.bad {
                    format!(" · {}", d.state.to_uppercase())
                } else {
                    String::new()
                }
            );
            // On a disk: only what is wrong now (the jobs' warnings are elsewhere).
            lines.retain(|(l, _)| arr.is_some() && *l == Level::Problem);
            let mut id = vec![];
            if !d.model.is_empty() && d.model != "-" {
                id.push(d.model.clone());
            }
            if !d.serial.is_empty() && d.serial != "-" {
                id.push(format!("serial {}", d.serial));
            }
            id.push(d.size.clone());
            lines.push(fine(id.join(" · ")));
            if arr.is_some() {
                lines.push(fine(format!("{} has {}", blk.name, disk_count(&blk.disks))));
            }
            // The menu's entries in a few words: "take offline · replace".
            let acts: Vec<String> = d
                .actions
                .iter()
                .map(|i| {
                    let l = i.1.split(" (").next().unwrap_or("");
                    l.split_whitespace()
                        .filter(|w| {
                            *w != d.name && *w != blk.name && !matches!(*w, "from" | "to" | "of")
                        })
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase()
                })
                .collect();
            if !acts.is_empty() {
                lines.push(fine(format!("Enter: {}", acts.join(" · "))));
            }
        }
        Col::Vol | Col::Snaps | Col::Jobs => {
            let v = &blk.vols[r.min(blk.vols.len().saturating_sub(1))];
            if v.placeholder {
                title = format!("{} · no volumes", blk.name);
                lines.push(fine(
                    "this array has no filesystem on it: add one with the backend's commands, or use it under LVM"
                        .into(),
                ));
            } else {
                let what = match v.v.kind.as_str() {
                    "dataset" => "ZFS dataset",
                    "zvol" => "ZFS volume (a block device)",
                    "subvolume" => "Btrfs subvolume",
                    "lv" => "LVM logical volume",
                    "mergerfs" => "mergerfs pool",
                    "partition" => "partition",
                    k => k,
                };
                title = format!("{} · {what} in {}", v.v.shown(), blk.name);
                let mut facts = vec![];
                if v.v.mount.starts_with('/') {
                    facts.push(format!("mounted {}", v.v.mount));
                } else {
                    facts.push("not mounted".into());
                }
                if !v.v.used.is_empty() {
                    facts.push(format!("{} used", v.v.used));
                }
                if matches!(v.v.kind.as_str(), "zvol" | "lv") {
                    facts.push(format!("size {}", v.v.size.trim_start_matches("zvol ")));
                }
                if !v.v.fs.is_empty() {
                    facts.push(v.v.fs.clone());
                }
                lines.push(fine(facts.join(" · ")));
            }
            let snaps = match &v.snaps {
                None => "snapshots: not on this kind of volume".to_string(),
                Some(s) if s.is_empty() => "snapshots: none · Ctrl+N on SNAPS takes one".into(),
                Some(s) => {
                    let mut l = format!("snapshots: {}", s.len());
                    if let Some(t) = s.first().and_then(|r| r.created) {
                        l.push_str(&format!(", newest {}", crate::timeutil::ago(h.now - t)));
                    }
                    if let Some(t) = v.snap_total {
                        l.push_str(&format!(", holding {}", crate::render::size(t)));
                    }
                    l.push_str(" · Enter on SNAPS lists them");
                    l
                }
            };
            let jobs = format!("{} · Enter on JOBS lists them", jobs_line(&v.jobs, h.now));
            if col == Col::Jobs {
                lines.push(fine(jobs));
                if !v.placeholder {
                    lines.push(fine(snaps));
                }
            } else {
                if !v.placeholder {
                    lines.push(fine(snaps));
                }
                lines.push(fine(jobs));
            }
        }
    }
    (title, lines)
}

fn mark(l: Level, t: &str) -> String {
    match l {
        Level::Problem => format!("✗ {t}"),
        Level::Warn => format!("! {t}"),
        Level::Fine => t.to_string(),
    }
}

/// `jobs: snap-media daily (ok 3h ago) · check-all daily`.
fn jobs_line(jobs: &[SchedView], now: i64) -> String {
    if jobs.is_empty() {
        return "jobs: none".into();
    }
    let parts: Vec<String> = jobs
        .iter()
        .map(|s| {
            let last = match (s.last, s.result.as_str()) {
                _ if s.running.is_some() => " (running)".to_string(),
                (Some(_), r) if crate::ops::schedule::found_something(r) => format!(" ({r})"),
                (Some(_), r) if !r.is_empty() && r != "success" => " (FAILED)".to_string(),
                (Some(t), _) => format!(" (ok {})", crate::timeutil::ago(now - t)),
                _ => String::new(),
            };
            format!("{} {}{last}", s.id, s.when)
        })
        .collect();
    format!("jobs: {}", parts.join(" · "))
}

/// The menu entries of a block's name cell.
pub fn spare_items(h: &Home) -> Vec<Item> {
    let mut m: Vec<Item> = vec![(
        'n',
        "New Array From Free Disks".to_string(),
        super::tree::Act::New,
    )];
    m.extend(h.global.iter().cloned());
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intervals() {
        assert_eq!(interval("daily"), Some(86_400));
        assert_eq!(interval("*-*-* 03:00"), Some(86_400));
        assert_eq!(interval("Sun 05:00"), Some(7 * 86_400));
        assert_eq!(interval("*:0/15"), None);
    }

    #[test]
    fn counting_disks() {
        let d = |bad: bool, st: &str| DiskView {
            bad,
            state: st.into(),
            ..Default::default()
        };
        assert_eq!(
            disk_count(&[d(false, "ok"), d(false, "ok")]),
            "2 disks, all ok"
        );
        let mut v: Vec<DiskView> = (0..11).map(|_| d(false, "online")).collect();
        v.push(d(true, "FAULTED"));
        assert_eq!(disk_count(&v), "12 disks: 11 ok, 1 faulted");
    }
}
