//! `bp repair ARRAY`: look at an array, say what is wrong in plain words, and walk
//! through the fix with the generic repair commands (`bp disk online`, `bp replace`,
//! `bp rebuild`). Every step that changes something is the native command, with its
//! own plan and checks; this only decides which steps to offer and in what order.

use std::collections::HashMap;

use clap::Args;
use serde::Serialize;
use serde_json::json;

use super::Ctx;
use super::repair::{self, DiskStateArgs, RebuildArgs, ReplaceArgs};
use crate::ask::{self, Fill};
use crate::model::{Array, Backend, Disk, Health, JSON_VERSION};
use crate::plan::Plan;
use crate::render::size;

#[derive(Args, Debug, Clone)]
#[command(after_help = "Examples:
  bp repair data            say what is wrong with data and walk through the fix
  bp repair data -n         the diagnosis and each step's plan, nothing changed
  bp repair data --yes      run the steps with the suggested disks, no questions
  bp repair data --json     the diagnosis as JSON (nothing changed)
Exit code: 0 nothing to fix or fixed, 1 a step failed or needs a disk, 2 bp can't fix it")]
pub struct RepairArgs {
    /// Array (left out: picked)
    pub array: Option<String>,
}

/// A free disk that could stand in for a failed member.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub disk: String,
    pub size: u64,
    pub kind: String,
    /// SMART overall result; None when it couldn't be read.
    pub smart_passed: Option<bool>,
}

impl Candidate {
    fn label(&self) -> String {
        let smart = match self.smart_passed {
            Some(true) => "SMART passed",
            Some(false) => "SMART FAILED",
            None => "SMART unknown",
        };
        format!(
            "{} ({}, {}, {smart})",
            self.disk,
            size(self.size),
            self.kind.to_uppercase()
        )
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "step", rename_all = "lowercase")]
pub enum Step {
    /// Bring a member back that was taken out on purpose.
    Online { disk: String },
    /// Swap a failed member (`old` as `bp replace` takes it) for a free disk.
    Replace {
        old: String,
        /// How the member is described to the user (`sde (faulty)`).
        what: String,
        /// The size the new disk needs, when known.
        needs: Option<u64>,
        kind: Option<String>,
        /// Free disks that fit, best first.
        candidates: Vec<Candidate>,
    },
    /// Fill an md slot that has no disk at all (`mdadm --add`).
    Add {
        what: String,
        needs: Option<u64>,
        kind: Option<String>,
        candidates: Vec<Candidate>,
    },
    /// `zpool clear`: reset error counters once the cause is dealt with.
    Clear,
    /// Read everything back and fix what can be fixed.
    Scrub,
}

impl Step {
    fn candidates(&self) -> Option<&[Candidate]> {
        match self {
            Step::Replace { candidates, .. } | Step::Add { candidates, .. } => Some(candidates),
            _ => None,
        }
    }

    fn describe(&self, array: &str) -> String {
        let need = |needs: &Option<u64>, kind: &Option<String>| {
            let mut v = vec![];
            if let Some(n) = needs {
                v.push(format!("at least {}", size(*n)));
            }
            if let Some(k) = kind {
                v.push(k.to_uppercase());
            }
            v.join(", ")
        };
        match self {
            Step::Online { disk } => {
                format!("bring {disk} back online (bp disk online {array} {disk})")
            }
            Step::Replace {
                what,
                needs,
                kind,
                candidates,
                ..
            } => match candidates.first() {
                Some(c) => format!("replace {what} with {}", c.label()),
                None => format!(
                    "replace {what}: no free disk fits (needs {}); add one, then run bp repair {array} again",
                    need(needs, kind)
                ),
            },
            Step::Add {
                what,
                needs,
                kind,
                candidates,
            } => match candidates.first() {
                Some(c) => format!("add {} in place of {what}", c.label()),
                None => format!(
                    "fill {what}: no free disk fits (needs {}); add one, then run bp repair {array} again",
                    need(needs, kind)
                ),
            },
            Step::Clear => format!("clear the error counters (zpool clear {array})"),
            Step::Scrub => format!("scrub, to read everything back (bp scrub {array} --follow)"),
        }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Diagnosis {
    /// What bp can fix, in order.
    pub steps: Vec<Step>,
    /// Why bp won't try (too many failed disks, no redundancy, not running).
    pub cannot: Vec<String>,
    /// Extra advice shown with the steps.
    pub notes: Vec<String>,
}

fn class(kind: &str) -> &'static str {
    if kind == "hdd" { "hdd" } else { "ssd" }
}

/// Free disks at least `needs` big, of the same kind, not failing SMART; the
/// smallest first, so a big disk isn't spent where a smaller one fits.
fn fitting(
    free: &[Candidate],
    needs: Option<u64>,
    kind: Option<&str>,
    taken: &[String],
) -> Vec<Candidate> {
    let mut v: Vec<Candidate> = free
        .iter()
        .filter(|c| !taken.contains(&c.disk))
        .filter(|c| needs.is_none_or(|n| c.size >= n))
        .filter(|c| kind.is_none_or(|k| class(&c.kind) == class(k)))
        .filter(|c| c.smart_passed != Some(false))
        .cloned()
        .collect();
    v.sort_by_key(|c| (c.smart_passed != Some(true), c.size));
    v
}

/// Decide what to do about an array. Pure, so the rules can be tested.
///
/// `kinds`: disk name -> hdd/ssd/nvme for every disk. `offline_md`: free disks that
/// still carry this md array's label (taken out with `bp disk offline`).
pub fn diagnose(
    a: &Array,
    free: &[Candidate],
    kinds: &HashMap<String, String>,
    offline_md: &[String],
) -> Diagnosis {
    let mut d = Diagnosis::default();
    let members = repair::members(a);
    let healthy: Vec<_> = members.iter().filter(|m| m.health == Health::Ok).collect();
    // What a new disk must match: the biggest working member and its kind.
    let needs_of = |own: Option<u64>| {
        own.or_else(|| healthy.iter().filter_map(|m| m.size).max())
            .or_else(|| members.iter().filter_map(|m| m.size).max())
    };
    let kind_of = |own: Option<&str>| {
        own.and_then(|k| kinds.get(k).cloned()).or_else(|| {
            healthy
                .iter()
                .filter_map(|m| m.disk.as_ref())
                .find_map(|k| kinds.get(k).cloned())
        })
    };
    let mut taken: Vec<String> = vec![];
    let mut replace = |d: &mut Diagnosis,
                       old: String,
                       what: String,
                       own_size,
                       own_disk: Option<&str>,
                       add: bool| {
        let needs = needs_of(own_size);
        let kind = kind_of(own_disk);
        let candidates = fitting(free, needs, kind.as_deref(), &taken);
        if let Some(c) = candidates.first() {
            taken.push(c.disk.clone());
        }
        d.steps.push(if add {
            Step::Add {
                what,
                needs,
                kind,
                candidates,
            }
        } else {
            Step::Replace {
                old,
                what,
                needs,
                kind,
                candidates,
            }
        });
    };

    match a.backends.as_slice() {
        [Backend::Zfs] => {
            if a.health == Health::Faulted {
                d.cannot.push(format!(
                    "pool {} is {}: more disks are missing or failed than its layout can survive. bp won't try; connect the missing disks if you can (zpool status {} shows which), or restore from a backup",
                    a.name,
                    a.health.as_str(),
                    a.name
                ));
                return d;
            }
            let mut replaced = false;
            for m in &members {
                let label = m
                    .disk
                    .clone()
                    .or(m.device.clone())
                    .unwrap_or_else(|| m.name.clone());
                match (m.state.as_str(), m.health) {
                    (_, Health::Ok) => {}
                    ("offline", _) if m.disk.is_some() || m.device.is_some() => {
                        d.steps.push(Step::Online { disk: label })
                    }
                    (st, _) => {
                        replaced = true;
                        replace(
                            &mut d,
                            label.clone(),
                            format!("{label} ({st})"),
                            m.size,
                            m.disk.as_deref(),
                            false,
                        )
                    }
                }
            }
            let errors = a.problems.iter().any(|p| p.contains(" errors"));
            let scrub_errors = a.scrub_errors.is_some_and(|e| e > 0);
            if scrub_errors {
                d.notes.push(format!(
                    "the last scrub found damaged data: zpool status -v {} lists the files; restore them from a backup",
                    a.name
                ));
            }
            if replaced {
                d.notes.push(
                    "once the resilver ends, bp clears the error counters (zpool clear)".into(),
                );
                d.steps.push(Step::Clear);
            } else if errors || scrub_errors {
                d.steps.push(Step::Clear);
                d.steps.push(Step::Scrub);
                d.notes.push(
                    "if the errors come back after the scrub, the disk (or its cable) is failing: bp replace it"
                        .into(),
                );
            }
        }
        [Backend::Mdadm] => {
            if a.health == Health::Faulted {
                d.cannot.push(format!(
                    "md array {} is not running. If its disks are all there, start it with bp mdadm assemble {}; if too many failed, bp can't rebuild it",
                    a.name, a.name
                ));
                return d;
            }
            let mut back = offline_md.iter();
            for m in &members {
                match m.state.as_str() {
                    "faulty" => {
                        let label = m
                            .disk
                            .clone()
                            .or(m.device.clone())
                            .unwrap_or_else(|| m.name.clone());
                        replace(
                            &mut d,
                            label.clone(),
                            format!("{label} (faulty)"),
                            m.size,
                            m.disk.as_deref(),
                            false,
                        )
                    }
                    "missing" => match back.next() {
                        Some(disk) => d.steps.push(Step::Online { disk: disk.clone() }),
                        None => replace(
                            &mut d,
                            String::new(),
                            "the missing disk".into(),
                            None,
                            None,
                            true,
                        ),
                    },
                    _ => {}
                }
            }
            if a.problems.iter().any(|p| p.contains("mismatched")) && d.steps.is_empty() {
                d.notes.push(format!(
                    "the last check found mismatched sectors; on raid1/10 that can be harmless (swap, unfinished writes). bp scrub {} checks again",
                    a.name
                ));
            }
        }
        [Backend::Btrfs] => {
            if a.problems.iter().any(|p| p == "not mounted") {
                d.cannot.push(format!(
                    "{} isn't mounted. Mount it first (add -o degraded when a device is missing), then run bp repair {} again",
                    a.name, a.name
                ));
                return d;
            }
            if a.health == Health::Degraded {
                replace(
                    &mut d,
                    "missing".into(),
                    "the missing device".into(),
                    None,
                    None,
                    false,
                );
            } else if a.problems.iter().any(|p| p.contains(" errs")) {
                d.steps.push(Step::Scrub);
                d.notes.push(
                    "device errors were counted (btrfs device stats); if they grow after the scrub, bp replace that disk"
                        .into(),
                );
            }
        }
        [Backend::Lvm] => {
            if a.health == Health::Degraded {
                d.cannot.push(format!(
                    "volume group {} has a PV missing. A VG on plain disks has no redundancy, so what was on it is gone; vgreduce --removemissing {} drops it from the VG (bp doesn't run this). LVM RAID made elsewhere: lvconvert --repair {}/LV",
                    a.name, a.name, a.name
                ));
            }
        }
        b if b.contains(&Backend::Snapraid) => {
            let mut seen: Vec<String> = vec![];
            for m in &members {
                let dir = m.name.rsplit(' ').next().unwrap_or(&m.name).to_string();
                if m.health == Health::Ok || seen.contains(&dir) {
                    continue;
                }
                seen.push(dir.clone());
                replace(
                    &mut d,
                    dir.clone(),
                    format!("{dir} (not mounted)"),
                    m.size,
                    m.disk.as_deref(),
                    false,
                );
            }
            if !d.steps.is_empty() {
                d.notes.push(
                    "if the disk is fine and only unmounted, mount it instead (mount DIR) and run bp repair again"
                        .into(),
                );
            }
        }
        b if b.contains(&Backend::Mergerfs) && a.health != Health::Ok => {
            d.cannot.push(format!(
                "{} is a mergerfs pool without SnapRAID parity: a lost branch can't be rebuilt. Mount it again if the disk is fine, or remove it (bp mergerfs branch remove)",
                a.name
            ));
        }
        _ => {}
    }
    d
}

/// Free disks, with their SMART result.
fn candidates(c: &Ctx, disks: &[Disk]) -> Vec<Candidate> {
    disks
        .iter()
        .filter(|d| d.is_free() && d.used_by.is_empty())
        .map(|d| Candidate {
            disk: d.name.clone(),
            size: d.size,
            kind: d.kind.clone(),
            smart_passed: crate::smart::read(c.host, &d.name).passed,
        })
        .collect()
}

fn ask_yes(prompt: &str) -> Result<bool, String> {
    use std::io::Write;
    eprint!("{prompt} [Y/n]: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let a = line.trim().to_lowercase();
    Ok(a != "n" && a != "no")
}

fn follow(c: &Ctx, a: &Array) -> Result<u8, String> {
    if c.exec.dry_run
        || !matches!(
            a.backends.as_slice(),
            [Backend::Zfs | Backend::Mdadm | Backend::Btrfs]
        )
    {
        return Ok(0);
    }
    if !c.json() {
        println!("Following the rebuild (Ctrl-C stops watching; the rebuild goes on):");
    }
    repair::rebuild(
        c,
        &RebuildArgs {
            array: Some(a.name.clone()),
            follow: true,
        },
    )
}

fn run_step(c: &Ctx, a: &Array, step: &Step, new: Option<String>) -> Result<u8, String> {
    let name = Some(a.name.clone());
    match step {
        Step::Online { disk } => repair::set_online(
            c,
            &DiskStateArgs {
                array: name,
                disk: Some(disk.clone()),
            },
            true,
        ),
        Step::Replace { old, .. } => repair::replace(
            c,
            &ReplaceArgs {
                array: name,
                old: Some(old.clone()),
                new,
                force: false,
            },
        ),
        Step::Add { .. } => super::mdadm::run(
            c,
            &super::mdadm::MdadmCmd::Add {
                array: name,
                device: new,
                force: false,
            },
        ),
        Step::Clear => {
            let mut p = Plan::new(format!("clear error counters on {}", a.name));
            p.run(&["zpool", "clear", &a.name]);
            c.execute(&p)
        }
        Step::Scrub => super::scrub::run(
            c,
            &super::scrub::ScrubArgs {
                arrays: vec![a.name.clone()],
                all: false,
                follow: !c.exec.dry_run,
                stop: false,
            },
        ),
    }
}

/// The diagnosis in words, and the exit code when there is nothing to run.
fn report(
    a: &Array,
    findings: &[crate::check::Finding],
    rebuilding: Option<&repair::Rebuild>,
    dg: &Diagnosis,
) -> (Vec<String>, Option<u8>) {
    let mut out = vec![format!(
        "{}  {}  {}",
        a.name,
        a.backend_label(),
        a.health.as_str().to_uppercase()
    )];
    for x in findings {
        out.push(format!("  {}: {}", x.level.word(), x.message));
    }
    out.push(String::new());
    if let Some(rb) = rebuilding {
        let pct = rb
            .percent
            .map(|p| format!(" ({p:.1}%)"))
            .unwrap_or_default();
        out.push(format!(
            "A {}{pct} is running; let it finish. Follow it: bp rebuild {} --follow",
            rb.what, a.name
        ));
        return (out, Some(0));
    }
    if !dg.cannot.is_empty() {
        for x in &dg.cannot {
            out.push(format!("bp can't fix this: {x}"));
        }
        return (out, Some(2));
    }
    if dg.steps.is_empty() {
        out.push("Nothing to repair.".into());
        if findings.iter().any(|x| x.level > crate::check::Level::Info) {
            out.push(format!(
                "The warnings above aren't failed disks; see bp check {}.",
                a.name
            ));
        }
        return (out, Some(0));
    }
    out.push("Steps:".into());
    for (i, s) in dg.steps.iter().enumerate() {
        out.push(format!("  {}. {}", i + 1, s.describe(&a.name)));
    }
    for n in &dg.notes {
        out.push(format!("note: {n}"));
    }
    let short = dg
        .steps
        .iter()
        .any(|s| s.candidates().is_some_and(|c| c.is_empty()));
    (out, short.then_some(1))
}

/// `bp repair [ARRAY]`.
pub fn repair(c: &Ctx, r: &RepairArgs) -> Result<u8, String> {
    let mut f = Fill::new(c);
    let inv = crate::detect::inventory(c.host);
    let rows = inv
        .arrays
        .iter()
        .map(|a| {
            vec![
                a.name.clone(),
                a.backend_label(),
                a.health.as_str().to_string(),
            ]
        })
        .collect();
    let name = f.pick(&r.array, "array", "arrays", ask::rows(rows), None)?;
    f.done();
    let a = inv
        .arrays
        .iter()
        .find(|a| a.name == name)
        .ok_or_else(|| format!("no array {name}; see bp array ls"))?;
    let findings = crate::check::check_array(
        c.host,
        a,
        crate::check::Limits::default(),
        crate::timeutil::now(),
    );
    let kinds: HashMap<String, String> = inv
        .disks
        .iter()
        .map(|d| (d.name.clone(), d.kind.clone()))
        .collect();
    // Disks taken out of this md array with bp disk offline keep its label.
    let m = c.machine();
    let offline_md: Vec<String> = m
        .block
        .devs
        .values()
        .filter(|d| {
            d.fstype.as_deref() == Some("linux_raid_member")
                && d.label
                    .as_deref()
                    .is_some_and(|l| l.rsplit(':').next() == Some(a.name.as_str()))
                && crate::safety::active_uses(&m, &d.kname).is_empty()
        })
        .map(|d| d.kname.clone())
        .collect();
    let rebuilding = repair::rebuild_state(c, a).filter(|r| r.running);
    let free = if rebuilding.is_some() {
        vec![]
    } else {
        candidates(c, &inv.disks)
    };
    let dg = diagnose(a, &free, &kinds, &offline_md);

    let (lines, code) = report(a, &findings, rebuilding.as_ref(), &dg);
    let runnable = code.is_none();
    if c.json() {
        let word = dg
            .steps
            .iter()
            .find_map(|s| s.candidates().and_then(|c| c.first()))
            .map(|c| c.disk.clone());
        super::print_json(json!({
            "version": JSON_VERSION, "array": a.name, "health": a.health.as_str(),
            "findings": findings, "rebuilding": rebuilding.as_ref().map(|r| json!({"what": r.what, "percent": r.percent})),
            "steps": dg.steps, "cannot": dg.cannot, "notes": dg.notes,
            // For bp configure's confirm window.
            "repair": {"lines": lines, "runnable": runnable, "confirm_word": word},
        }));
        return Ok(if !dg.cannot.is_empty() { 2 } else { 0 });
    }
    for l in &lines {
        println!("{l}");
    }
    if let Some(code) = code {
        return Ok(code);
    }
    let interactive = ask::can_ask(c);
    if !c.exec.dry_run && !c.exec.yes && !interactive {
        return Err(format!(
            "add --yes to run these steps (or --dry-run to see their plans): bp repair {} --yes",
            a.name
        ));
    }

    let mut pending = false;
    for (i, s) in dg.steps.iter().enumerate() {
        println!();
        let mut new = s
            .candidates()
            .and_then(|c| c.first())
            .map(|c| c.disk.clone());
        if c.exec.dry_run {
            println!("Step {}: {}", i + 1, s.describe(&a.name));
        } else if !c.exec.yes {
            // More than one disk fits: let the user choose (the suggestion is first).
            if let Some(cs) = s.candidates().filter(|c| c.len() > 1) {
                let items: Vec<ask::Item> = cs
                    .iter()
                    .map(|x| ask::Item {
                        value: x.disk.clone(),
                        label: x.label(),
                    })
                    .collect();
                new = Some(f.pick_raw("new disk", "free disks that fit (best first)", &items)?);
            }
            let what = match (s, &new) {
                (Step::Replace { what, .. }, Some(n)) => format!("replace {what} with {n}"),
                (Step::Add { what, .. }, Some(n)) => format!("add {n} in place of {what}"),
                _ => s.describe(&a.name),
            };
            if !ask_yes(&format!("Step {}: {what}?", i + 1))? {
                println!("Stopped; nothing more was changed.");
                return Ok(1);
            }
        }
        // zpool clear only makes sense once the resilver is over.
        if matches!(s, Step::Clear) && pending {
            pending = false;
            let code = follow(c, a)?;
            if code != 0 {
                return Ok(code);
            }
        }
        let code = run_step(c, a, s, new)?;
        if code != 0 {
            return Ok(code);
        }
        pending |= matches!(
            s,
            Step::Replace { .. } | Step::Add { .. } | Step::Online { .. }
        );
    }
    if pending {
        let code = follow(c, a)?;
        if code != 0 {
            return Ok(code);
        }
    }
    if !c.exec.dry_run && a.backends.contains(&Backend::Snapraid) {
        println!("\nWhen you're done: bp snapraid sync");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DiskNode, Member};

    fn member(disk: Option<&str>, state: &str, health: Health, size: Option<u64>) -> DiskNode {
        DiskNode::Member(Member {
            name: disk
                .map(|d| format!("/dev/{d}"))
                .unwrap_or("(missing)".into()),
            disk: disk.map(String::from),
            device: disk.map(String::from),
            size,
            model: None,
            serial: None,
            by_id: None,
            state: state.into(),
            health,
        })
    }

    fn array(backend: Backend, health: Health, disks: Vec<DiskNode>, problems: &[&str]) -> Array {
        let mut a = Array {
            name: String::new(),
            backends: vec![],
            layers: vec![],
            layout: String::new(),
            uuid: None,
            size: None,
            used: None,
            health,
            problems: vec![],
            last_scrub: None,
            last_scrub_time: None,
            scrub_errors: None,
            last_sync_time: None,
            fragmentation: None,
            mountpoint: None,
            device: None,
            disks: vec![],
            volumes: vec![],
        };
        a.name = "data".into();
        a.backends = vec![backend];
        a.health = health;
        a.disks = disks;
        a.problems = problems.iter().map(|s| s.to_string()).collect();
        a
    }

    const T: u64 = 1 << 40;

    fn free() -> Vec<Candidate> {
        let c = |d: &str, s: u64, k: &str, p: Option<bool>| Candidate {
            disk: d.into(),
            size: s,
            kind: k.into(),
            smart_passed: p,
        };
        vec![
            c("sdx", 8 * T, "hdd", Some(true)),
            c("sdy", 4 * T, "hdd", Some(true)),
            c("sdz", 4 * T, "hdd", Some(false)),
            c("nvme1n1", 4 * T, "nvme", Some(true)),
            c("sdw", 2 * T, "hdd", Some(true)),
        ]
    }

    fn kinds() -> HashMap<String, String> {
        ["sda", "sdb", "sdc", "sde"]
            .iter()
            .map(|d| (d.to_string(), "hdd".to_string()))
            .collect()
    }

    #[test]
    fn md_faulty_gets_smallest_fitting_healthy_disk() {
        let a = array(
            Backend::Mdadm,
            Health::Degraded,
            vec![
                member(Some("sda"), "active", Health::Ok, Some(4 * T)),
                member(Some("sdb"), "active", Health::Ok, Some(4 * T)),
                member(Some("sde"), "faulty", Health::Faulted, Some(4 * T)),
            ],
            &["sde is faulty"],
        );
        let d = diagnose(&a, &free(), &kinds(), &[]);
        assert!(d.cannot.is_empty());
        match &d.steps[..] {
            [
                Step::Replace {
                    old, candidates, ..
                },
            ] => {
                assert_eq!(old, "sde");
                let names: Vec<&str> = candidates.iter().map(|c| c.disk.as_str()).collect();
                // too small (sdw), failing SMART (sdz) and other kind (nvme) are left out
                assert_eq!(names, ["sdy", "sdx"]);
            }
            s => panic!("{s:?}"),
        }
        assert_eq!(
            d.steps[0].describe("data"),
            "replace sde (faulty) with sdy (4.0T, HDD, SMART passed)"
        );
    }

    #[test]
    fn md_missing_slot_prefers_disk_taken_offline() {
        let a = array(
            Backend::Mdadm,
            Health::Degraded,
            vec![
                member(Some("sda"), "active", Health::Ok, Some(4 * T)),
                member(None, "missing", Health::Faulted, None),
                member(None, "missing", Health::Faulted, None),
            ],
            &[],
        );
        let d = diagnose(&a, &free(), &kinds(), &["sdc".into()]);
        assert!(matches!(&d.steps[0], Step::Online { disk } if disk == "sdc"));
        assert!(matches!(&d.steps[1], Step::Add { candidates, .. } if candidates[0].disk == "sdy"));
    }

    #[test]
    fn zfs_rules() {
        // faulted pool: explain, don't try
        let a = array(Backend::Zfs, Health::Faulted, vec![], &[]);
        assert!(!diagnose(&a, &free(), &kinds(), &[]).cannot.is_empty());
        // offline member: online; unavailable member: replace, then clear
        let a = array(
            Backend::Zfs,
            Health::Degraded,
            vec![
                member(Some("sda"), "online", Health::Ok, Some(4 * T)),
                member(Some("sdb"), "offline", Health::Degraded, Some(4 * T)),
                member(Some("sdc"), "unavail", Health::Faulted, Some(4 * T)),
            ],
            &[],
        );
        let d = diagnose(&a, &free(), &kinds(), &[]);
        assert!(matches!(&d.steps[0], Step::Online { disk } if disk == "sdb"));
        assert!(matches!(&d.steps[1], Step::Replace { old, .. } if old == "sdc"));
        assert!(matches!(&d.steps[2], Step::Clear));
        // errors on a healthy pool: clear and scrub
        let a = array(
            Backend::Zfs,
            Health::Ok,
            vec![member(Some("sda"), "online", Health::Ok, Some(4 * T))],
            &["sda: 3 read, 0 write, 0 checksum errors"],
        );
        let d = diagnose(&a, &free(), &kinds(), &[]);
        assert!(matches!(&d.steps[..], [Step::Clear, Step::Scrub]));
    }

    #[test]
    fn no_fit_and_no_redundancy() {
        let a = array(
            Backend::Mdadm,
            Health::Degraded,
            vec![
                member(Some("sda"), "active", Health::Ok, Some(16 * T)),
                member(Some("sde"), "faulty", Health::Faulted, Some(16 * T)),
            ],
            &[],
        );
        let d = diagnose(&a, &free(), &kinds(), &[]);
        assert!(d.steps[0].candidates().unwrap().is_empty());
        assert!(
            d.steps[0]
                .describe("data")
                .contains("no free disk fits (needs at least 16T, HDD)")
        );
        let a = array(Backend::Lvm, Health::Degraded, vec![], &["1 PV missing"]);
        assert!(diagnose(&a, &free(), &kinds(), &[]).cannot[0].contains("no redundancy"));
        let a = array(
            Backend::Btrfs,
            Health::Degraded,
            vec![],
            &["mounted with -o degraded (a device is missing)"],
        );
        let d = diagnose(&a, &free(), &kinds(), &[]);
        assert!(matches!(&d.steps[0], Step::Replace { old, .. } if old == "missing"));
    }
}
