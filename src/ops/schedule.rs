//! `bp schedule`: tasks from `/etc/blockplane/config.json`, run by systemd timers that
//! bp writes. No daemon: each timer starts a oneshot service whose `ExecStart=` lines
//! are plain `bp` commands, so what a timer does is what you can run by hand.

use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Ctx, print_json};
use crate::model::JSON_VERSION;
use crate::plan::{Plan, Step};

pub const CONFIG: &str = "/etc/blockplane/config.json";
const UNIT_DIR: &str = "/etc/systemd/system";
const PREFIX: &str = "blockplane-";

#[derive(Subcommand)]
pub enum ScheduleCmd {
    /// Each schedule in the config, its next and last run, and the last result
    Ls,
    /// Write the systemd timers for the config (and remove ones no longer in it)
    Apply,
    /// Run a schedule now, through its systemd service (output in the journal)
    Run {
        id: Option<String>,
        /// Start it and return; the job keeps running (see `bp schedule ls`, `log`)
        #[arg(long)]
        no_wait: bool,
    },
    /// What a job's last run printed; while it runs, follow it to the end
    Log { id: Option<String> },
    /// Add a schedule to the config and write its timer (asks for what's left out)
    #[command(after_help = "Examples:
  bp schedule add                                         asks for everything
  bp schedule add scrub-tank --task scrub --target tank --when monthly
  bp schedule add snap-media --task snapshot --backend zfs --target tank/media \\
      --when hourly --keep-hourly 24 --keep-daily 14
  bp schedule add health --task check --when '*:0/15'")]
    Add(AddArgs),
    /// Remove a schedule from the config and its timer
    #[command(visible_alias = "rm")]
    Remove { id: Option<String> },
}

#[derive(clap::Args, Debug, Default)]
pub struct AddArgs {
    /// Schedule id: letters, digits, - and _ (left out: suggested from task and target)
    pub id: Option<String>,
    /// snapshot, scrub, check, snapraid-sync or snapraid-scrub
    #[arg(long)]
    pub task: Option<String>,
    /// Array (scrub, check; left out or `all`: every one), dataset or mount point (snapshot)
    #[arg(long)]
    pub target: Option<String>,
    /// snapshot: zfs or btrfs
    #[arg(long)]
    pub backend: Option<String>,
    /// When: a systemd calendar expression (hourly, daily, weekly, monthly, "Sun 03:00",
    /// "*-*-01 02:00")
    #[arg(long)]
    pub when: Option<String>,
    /// snapshot: also every dataset below (ZFS)
    #[arg(short, long)]
    pub recursive: bool,
    /// snapshot retention: how many hourly snapshots to keep
    #[arg(long)]
    pub keep_hourly: Option<usize>,
    #[arg(long)]
    pub keep_daily: Option<usize>,
    #[arg(long)]
    pub keep_weekly: Option<usize>,
    #[arg(long)]
    pub keep_monthly: Option<usize>,
    /// snapraid-sync / snapraid-scrub: stop the sync past this many deleted files
    #[arg(long)]
    pub max_deleted: Option<usize>,
    /// snapraid-scrub: percent of the array to check
    #[arg(long)]
    pub percent: Option<u32>,
    /// snapraid-scrub: then repair the blocks the scrub found bad
    #[arg(long)]
    pub fix: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub schedules: Vec<Schedule>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Schedule {
    pub id: String,
    pub task: String,
    /// snapshot: `zfs` or `btrfs`, required (as in `bp snapshot create BACKEND TARGET`).
    #[serde(default)]
    pub backend: Option<String>,
    /// What the task works on; `all` (or nothing) for every array.
    #[serde(default)]
    pub target: Option<String>,
    /// A systemd OnCalendar expression (`hourly`, `daily`, `Sun 03:00`).
    pub when: String,
    /// snapshot: also every dataset below (ZFS).
    #[serde(default)]
    pub recursive: bool,
    /// snapshot: retention, as `bp snapshot prune --keep-*`.
    #[serde(default)]
    pub keep: Option<Keep>,
    /// snapraid-sync / snapraid-scrub: stop the sync past this many deleted files
    /// (`bp snapraid sync --max-deleted`, default 50).
    #[serde(default)]
    pub max_deleted: Option<usize>,
    /// snapraid-scrub: percent of the array to check (`-p`).
    #[serde(default)]
    pub percent: Option<u32>,
    /// snapraid-scrub: then repair the blocks the scrub found bad (`bp snapraid fix -e`).
    #[serde(default)]
    pub fix: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Keep {
    #[serde(default)]
    pub hourly: usize,
    #[serde(default)]
    pub daily: usize,
    #[serde(default)]
    pub weekly: usize,
    #[serde(default)]
    pub monthly: usize,
}

/// Tasks a schedule can run so far. The spec's disk-check comes with its command.
const TASKS: &[&str] = &[
    "snapshot",
    "check",
    "scrub",
    "snapraid-sync",
    "snapraid-scrub",
];

pub fn load(text: &str) -> Result<Config, String> {
    let c: Config = serde_json::from_str(text).map_err(|e| format!("{CONFIG}: {e}"))?;
    let mut ids: Vec<&str> = vec![];
    for s in &c.schedules {
        if s.id.is_empty()
            || s.id.len() > 32
            || !s
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "schedule id may use letters, digits, - and _ (up to 32): {:?}",
                s.id
            ));
        }
        if ids.contains(&s.id.as_str()) {
            return Err(format!("schedule id {} is used twice", s.id));
        }
        ids.push(&s.id);
        if !TASKS.contains(&s.task.as_str()) {
            return Err(format!(
                "schedule {}: task {:?} isn't supported yet (supported: {})",
                s.id,
                s.task,
                TASKS.join(", ")
            ));
        }
        if s.task == "snapshot" && target(s).is_none() {
            return Err(format!(
                "schedule {}: a snapshot needs a target (dataset or mount point)",
                s.id
            ));
        }
        if s.task == "snapshot" && !matches!(s.backend.as_deref(), Some("zfs" | "btrfs")) {
            return Err(format!(
                "schedule {}: a snapshot needs \"backend\": \"zfs\" or \"btrfs\"",
                s.id
            ));
        }
        if s.when.trim().is_empty() || s.when.contains('\n') {
            return Err(format!("schedule {}: when is empty", s.id));
        }
    }
    Ok(c)
}

fn target(s: &Schedule) -> Option<&str> {
    s.target.as_deref().filter(|t| !t.is_empty() && *t != "all")
}

/// The `bp` commands the service runs, in order.
pub fn commands(s: &Schedule) -> Vec<Vec<String>> {
    let base = |args: &[&str]| -> Vec<String> {
        ["--no-input", "--yes"]
            .iter()
            .chain(args)
            .map(|a| a.to_string())
            .collect()
    };
    match s.task.as_str() {
        "snapshot" => {
            let t = target(s).unwrap_or_default();
            let b = s.backend.as_deref().unwrap_or_default();
            let mut create = base(&["snapshot", "create", b, t, "--label", &s.id]);
            if s.recursive {
                create.push("-r".into());
            }
            let mut out = vec![create];
            if let Some(k) = &s.keep {
                let mut prune = base(&["snapshot", "prune", b, t, "--label", &s.id]);
                if s.recursive {
                    prune.push("-r".into());
                }
                for (flag, n) in [
                    ("--keep-hourly", k.hourly),
                    ("--keep-daily", k.daily),
                    ("--keep-weekly", k.weekly),
                    ("--keep-monthly", k.monthly),
                ] {
                    if n > 0 {
                        prune.extend([flag.to_string(), n.to_string()]);
                    }
                }
                out.push(prune);
            }
            out
        }
        // Followed to the end, so the result is recorded and a scrub that finds errors
        // fails the run (exit 2) where `bp schedule ls` and hooks see it.
        "scrub" => {
            let mut v = base(&["scrub"]);
            match target(s) {
                Some(t) => v.push(t.to_string()),
                None => v.push("--all".into()),
            }
            v.push("--follow".into());
            vec![v]
        }
        "snapraid-sync" | "snapraid-scrub" => {
            let mut sync = base(&["snapraid", "sync"]);
            if let Some(n) = s.max_deleted {
                sync.extend(["--max-deleted".into(), n.to_string()]);
            }
            let mut out = vec![sync];
            if s.task == "snapraid-scrub" {
                let mut scrub = base(&["snapraid", "scrub"]);
                if let Some(p) = s.percent {
                    scrub.extend(["--percent".into(), p.to_string()]);
                }
                out.push(scrub);
                if s.fix {
                    // Refuses (and the run fails, visibly) when a whole disk is missing.
                    out.push(base(&["snapraid", "fix", "--bad-blocks"]));
                }
            }
            out
        }
        _ => {
            let mut v = base(&["check"]);
            v.extend(target(s).map(String::from));
            vec![v]
        }
    }
}

/// systemd quoting for one ExecStart= word.
fn unit_word(w: &str) -> String {
    if !w.is_empty()
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@+".contains(c))
    {
        w.to_string()
    } else {
        format!("\"{}\"", w.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

/// The `.service` and `.timer` files for a schedule.
pub fn units(s: &Schedule, bp: &str, config: &str) -> (String, String) {
    let head =
        format!("# Written by `bp schedule apply` from {config}; changes here are overwritten.\n");
    let what = format!("{} {}", s.task, target(s).unwrap_or("all"));
    let mut service = format!(
        "{head}[Unit]\nDescription=blockplane {}: {what}\n\n[Service]\nType=oneshot\n",
        s.id
    );
    for argv in commands(s) {
        let words: Vec<String> = std::iter::once(bp.to_string())
            .chain(argv)
            .map(|w| unit_word(&w))
            .collect();
        service.push_str(&format!("ExecStart={}\n", words.join(" ")));
    }
    let timer = format!(
        "{head}[Unit]\nDescription=blockplane {}: {what}\n\n[Timer]\nOnCalendar={}\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n",
        s.id,
        s.when.trim()
    );
    (service, timer)
}

fn unit_path(id: &str, kind: &str) -> String {
    format!("{UNIT_DIR}/{PREFIX}{id}.{kind}")
}

/// Ids of the schedules whose units are installed now.
fn installed(c: &Ctx) -> Vec<String> {
    let mut ids: Vec<String> = c
        .host
        .list(UNIT_DIR)
        .into_iter()
        .filter_map(|f| {
            f.strip_prefix(PREFIX)?
                .strip_suffix(".timer")
                .map(String::from)
        })
        .collect();
    ids.sort();
    ids
}

/// The plan that makes the installed units match the config.
pub fn plan_apply(
    cfg: &Config,
    bp: &str,
    config: &str,
    read: &dyn Fn(&str) -> Option<String>,
    installed: &[String],
) -> Plan {
    let mut p = Plan::new("apply schedules");
    let mut restart: Vec<String> = vec![];
    for s in &cfg.schedules {
        let (service, timer) = units(s, bp, config);
        let mut changed = false;
        for (path, content) in [
            (unit_path(&s.id, "service"), service),
            (unit_path(&s.id, "timer"), timer),
        ] {
            if read(&path).as_deref() != Some(content.as_str()) {
                p.push(Step::WriteFile { path, content });
                changed = true;
            }
        }
        if changed {
            restart.push(format!("{PREFIX}{}.timer", s.id));
        }
    }
    let mut removed = vec![];
    for id in installed {
        if !cfg.schedules.iter().any(|s| &s.id == id) {
            p.run(&[
                "systemctl",
                "disable",
                "--now",
                &format!("{PREFIX}{id}.timer"),
            ]);
            p.run(&[
                "rm",
                "-f",
                &unit_path(id, "timer"),
                &unit_path(id, "service"),
            ]);
            removed.push(id.clone());
        }
    }
    if p.steps.is_empty() {
        return Plan::unchanged(format!(
            "apply schedules ({} in the config)",
            cfg.schedules.len()
        ));
    }
    p.run(&["systemctl", "daemon-reload"]);
    for t in &restart {
        p.run(&["systemctl", "enable", t]);
        p.run(&["systemctl", "restart", t]);
    }
    p.action = format!(
        "apply schedules: {} written, {} removed",
        restart.len(),
        removed.len()
    );
    p
}

/// The tasks `bp schedule add` offers, with a line each and a default `when`.
const TASK_INFO: &[(&str, &str, &str)] = &[
    (
        "snapshot",
        "snapshots with retention (ZFS dataset or Btrfs subvolume)",
        "hourly",
    ),
    (
        "scrub",
        "scrub arrays to find and fix silent corruption (bp scrub --follow)",
        "*-*-01 02:00",
    ),
    (
        "check",
        "health check of arrays and disks (bp check)",
        "hourly",
    ),
    (
        "snapraid-sync",
        "update SnapRAID parity (snapraid sync)",
        "*-*-* 03:00",
    ),
    (
        "snapraid-scrub",
        "SnapRAID sync, then scrub part of the array",
        "Sun 05:00",
    ),
];

const WHEN_PRESETS: &[(&str, &str)] = &[
    ("*:0/15", "every 15 minutes"),
    ("hourly", "every hour"),
    ("*-*-* 03:00", "every day at 03:00"),
    ("Sun 03:00", "every Sunday at 03:00"),
    ("*-*-01 02:00", "the 1st of every month at 02:00"),
];

/// The config file as JSON, or a new one. Other keys (check limits) are kept.
fn raw_config(c: &Ctx, config: &str) -> Result<serde_json::Value, String> {
    match c.host.read(config) {
        Some(t) if !t.trim().is_empty() => {
            let v: serde_json::Value =
                serde_json::from_str(&t).map_err(|e| format!("{config}: {e}"))?;
            if !v.is_object() {
                return Err(format!("{config}: not a JSON object"));
            }
            Ok(v)
        }
        _ => Ok(json!({"version": 1, "schedules": []})),
    }
}

/// Write the config and bring the timers in line with it, in one plan.
fn plan_write(
    c: &Ctx,
    config: &str,
    bp: &str,
    action: String,
    v: &serde_json::Value,
) -> Result<Plan, String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| e.to_string())? + "\n";
    let cfg = load(&text)?;
    let mut p = Plan::new(action);
    if let Some(dir) = std::path::Path::new(config).parent() {
        p.push(Step::Mkdir {
            path: dir.to_string_lossy().into_owned(),
        });
    }
    p.push(Step::WriteFile {
        path: config.to_string(),
        content: text,
    });
    if super::systemd_running(c.host) || c.exec.dry_run {
        let read = |p: &str| c.host.read(p);
        let apply = plan_apply(&cfg, bp, config, &read, &installed(c));
        p.steps.extend(apply.steps);
        p.warnings.extend(apply.warnings);
    } else {
        p.warnings.push(
            "systemd isn't running here: the config is written, the timers aren't (bp schedule apply)"
                .into(),
        );
    }
    Ok(p)
}

/// Jobs that name a mount path (a Btrfs snapshot target) follow it when the mount
/// moves (`bp volume move`): their target is rewritten and the units with it.
/// None when no job names it.
pub fn plan_retarget(c: &Ctx, from: &str, to: &str) -> Option<Plan> {
    let mut v = raw_config(c, CONFIG).ok()?;
    let mut ids = vec![];
    for s in v["schedules"].as_array_mut()? {
        if s["target"].as_str() == Some(from) {
            s["target"] = json!(to);
            ids.push(s["id"].as_str().unwrap_or_default().to_string());
        }
    }
    if ids.is_empty() {
        return None;
    }
    let mut p = plan_write(
        c,
        CONFIG,
        &bp_path(),
        format!("point jobs {} at {to}", ids.join(", ")),
        &v,
    )
    .ok()?;
    p.notes
        .push(format!("jobs {} now use {to}", ids.join(", ")));
    Some(p)
}

fn plan_remove(c: &Ctx, config: &str, bp: &str, id: &str) -> Result<Plan, String> {
    let mut v = raw_config(c, config)?;
    let list = v["schedules"]
        .as_array_mut()
        .ok_or_else(|| format!("no schedules in {config}"))?;
    let before = list.len();
    list.retain(|s| s["id"] != id);
    if list.len() == before {
        return Err(format!("no schedule {id} in {config}"));
    }
    plan_write(c, config, bp, format!("remove schedule {id}"), &v)
}

/// A suggested id: `scrub-tank`, `snapshot-tank-media`, `check`.
fn suggest_id(task: &str, target: Option<&str>) -> String {
    let mut id = task.to_string();
    if let Some(t) = target {
        id.push('-');
        id.push_str(
            &t.trim_matches('/')
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || ch == '_' {
                        ch
                    } else {
                        '-'
                    }
                })
                .collect::<String>(),
        );
    }
    id.chars()
        .take(32)
        .collect::<String>()
        .trim_end_matches('-')
        .to_string()
}

fn plan_add(c: &Ctx, config: &str, bp: &str, a: &AddArgs) -> Result<Plan, String> {
    use crate::ask::{Fill, Item};
    let mut f = Fill::new(c);
    let task = f.pick(
        &a.task,
        "task",
        "what the schedule runs",
        crate::ask::rows(
            TASK_INFO
                .iter()
                .map(|(t, d, _)| vec![t.to_string(), d.to_string()])
                .collect(),
        ),
        Some("--task"),
    )?;
    let Some(&(_, _, default_when)) = TASK_INFO.iter().find(|(t, _, _)| *t == task) else {
        return Err(format!(
            "unknown task {task}; one of: {}",
            TASK_INFO.iter().map(|t| t.0).collect::<Vec<_>>().join(", ")
        ));
    };
    let mut backend = a.backend.clone();
    let mut target = a.target.clone();
    match task.as_str() {
        "snapshot" => {
            if target.is_none() {
                let m = c.machine();
                let ts = super::snapshot::targets(c, &m, None)?;
                if ts.is_empty() {
                    return Err(
                        "nothing to snapshot: no ZFS datasets or mounted Btrfs subvolumes".into(),
                    );
                }
                let items: Vec<Item> = crate::ask::rows(
                    ts.iter()
                        .map(|(b, t)| {
                            vec![format!("{}:{t}", super::snapshot::b_word(*b)), t.clone()]
                        })
                        .collect(),
                );
                let v = f.pick_raw("target", "what to snapshot", &items)?;
                let (b, t) = v.split_once(':').unwrap_or(("", &v));
                if backend.is_none() {
                    backend = Some(b.to_string());
                    f.add_word("--backend");
                    f.add_word(b);
                }
                target = Some(t.to_string());
                f.add_word("--target");
                f.add_word(t);
            }
            let b = f.pick(
                &backend,
                "backend",
                "the target's backend",
                vec![Item::plain("zfs"), Item::plain("btrfs")],
                Some("--backend"),
            )?;
            backend = Some(b);
        }
        "scrub" | "check" => {
            // Left out in a script: every array, as in `bp check` / `bp scrub --all`.
            if target.is_none() && !crate::ask::can_ask(c) {
                target = Some("all".into());
            }
            if target.is_none() {
                let inv = crate::detect::inventory(c.host);
                let mut rows = vec![vec!["all".to_string(), "every array".to_string()]];
                for x in &inv.arrays {
                    if task == "check" || super::scrub::kind(x).is_ok() {
                        rows.push(vec![x.name.clone(), x.layout.clone()]);
                    }
                }
                let t = f.pick(
                    &None,
                    "target",
                    "which arrays",
                    crate::ask::rows(rows),
                    Some("--target"),
                )?;
                target = Some(t);
            }
        }
        _ => {
            if target.is_some() {
                return Err(format!("{task} takes no --target (it uses snapraid.conf)"));
            }
        }
    }
    let when = match &a.when {
        Some(w) => w.clone(),
        None => {
            let mut rows: Vec<Vec<String>> = vec![vec![
                default_when.to_string(),
                "suggested for this task".to_string(),
            ]];
            for (w, d) in WHEN_PRESETS.iter().filter(|(w, _)| *w != default_when) {
                rows.push(vec![w.to_string(), d.to_string()]);
            }
            rows.push(vec![
                "other".into(),
                "type a systemd calendar expression".into(),
            ]);
            let mut w = f.pick_raw("when", "when it runs", &crate::ask::rows(rows))?;
            if w == "other" {
                w = f.text_raw(
                    "when",
                    "When (see man systemd.time, e.g. Mon..Fri 22:00)",
                    None,
                )?;
            }
            f.add_word("--when");
            f.add_word(&w);
            w
        }
    };
    let mut keep = [a.keep_hourly, a.keep_daily, a.keep_weekly, a.keep_monthly];
    let mut warnings = vec![];
    if task == "snapshot" && keep.iter().all(Option::is_none) {
        if crate::ask::can_ask(c) {
            let def = if when.contains("hourly") || when.starts_with("*:") {
                "24 14 8 12"
            } else {
                "0 14 8 12"
            };
            let line = f.text_raw(
                "keep",
                "Keep how many hourly, daily, weekly, monthly snapshots",
                Some(def),
            )?;
            let n: Vec<usize> = line
                .split_whitespace()
                .map(|x| x.parse().map_err(|_| format!("not a number: {x}")))
                .collect::<Result<_, String>>()?;
            if n.len() != 4 {
                return Err("give four numbers: hourly daily weekly monthly".into());
            }
            for (i, flag) in [
                "--keep-hourly",
                "--keep-daily",
                "--keep-weekly",
                "--keep-monthly",
            ]
            .iter()
            .enumerate()
            {
                if n[i] > 0 {
                    keep[i] = Some(n[i]);
                    f.add_word(flag);
                    f.add_word(&n[i].to_string());
                }
            }
        } else {
            warnings.push("no --keep-*: these snapshots are never pruned".to_string());
        }
    }
    let def_id = suggest_id(&task, target.as_deref());
    let id = if a.id.is_none() && !crate::ask::can_ask(c) {
        def_id
    } else {
        f.text(&a.id, "id", "Schedule id", Some(&def_id), None)?
    };
    f.done();

    if c.host.has("systemd-analyze")
        && !c
            .host
            .run(&["systemd-analyze", "calendar", when.trim()])
            .is_some_and(|o| o.ok)
    {
        return Err(format!(
            "{when:?} isn't a systemd calendar expression (see man systemd.time)"
        ));
    }
    let mut s = serde_json::Map::new();
    s.insert("id".into(), json!(id));
    s.insert("task".into(), json!(task));
    if let Some(b) = &backend {
        s.insert("backend".into(), json!(b));
    }
    if let Some(t) = target.as_ref().filter(|t| *t != "all") {
        s.insert("target".into(), json!(t));
    }
    s.insert("when".into(), json!(when));
    if a.recursive {
        s.insert("recursive".into(), json!(true));
    }
    if keep.iter().any(Option::is_some) {
        let mut k = serde_json::Map::new();
        for (name, n) in ["hourly", "daily", "weekly", "monthly"].iter().zip(keep) {
            if let Some(n) = n {
                k.insert(name.to_string(), json!(n));
            }
        }
        s.insert("keep".into(), json!(k));
    }
    if let Some(n) = a.max_deleted {
        s.insert("max_deleted".into(), json!(n));
    }
    if let Some(n) = a.percent {
        s.insert("percent".into(), json!(n));
    }
    if a.fix {
        s.insert("fix".into(), json!(true));
    }
    let mut v = raw_config(c, config)?;
    if v.get("schedules").is_none() {
        v["schedules"] = json!([]);
    }
    let list = v["schedules"]
        .as_array_mut()
        .ok_or_else(|| format!("{config}: schedules isn't a list"))?;
    if list.iter().any(|x| x["id"] == id.as_str()) {
        return Err(format!(
            "schedule {id} already exists; pick another id or bp schedule remove {id} first"
        ));
    }
    list.push(serde_json::Value::Object(s));
    let mut p = plan_write(
        c,
        config,
        bp,
        format!("add schedule {id} ({task}, {when})"),
        &v,
    )?;
    let cfg = load(&serde_json::to_string(&v).unwrap_or_default())?;
    if let Some(sched) = cfg.schedules.iter().find(|x| x.id == id) {
        for cmd in commands(sched) {
            p.notes.push(format!("runs: bp {}", cmd.join(" ")));
        }
    }
    p.warnings.extend(warnings);
    Ok(p)
}

/// A job as systemd sees it now.
#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
pub struct JobState {
    pub next: Option<i64>,
    pub last: Option<i64>,
    /// The last finished run in words (see `outcome`); empty: never ran.
    pub result: String,
    /// Running now (started by its timer, `bp schedule run` or anyone): since when.
    pub running: Option<i64>,
    /// The last "NN%" the running job printed (scrub, snapraid sync), if any.
    pub progress: Option<String>,
}

/// The job's state: timer, the service's last result, and whether it runs now (with
/// the progress it last printed).
pub fn job_state(c: &Ctx, id: &str, task: &str) -> JobState {
    let t = show(
        c,
        &format!("{PREFIX}{id}.timer"),
        &["NextElapseUSecRealtime", "LastTriggerUSec"],
    );
    let unit = format!("{PREFIX}{id}.service");
    let r = show(
        c,
        &unit,
        &[
            "Result",
            "ExecMainStatus",
            "ActiveState",
            "ExecMainStartTimestamp",
            "InvocationID",
        ],
    );
    let running = matches!(r[2].as_str(), "activating" | "active" | "reloading");
    let started = unix(&r[3]);
    let progress = if running && !r[4].is_empty() {
        let field = format!("_SYSTEMD_INVOCATION_ID={}", r[4]);
        c.host
            .run_root(&[
                "journalctl",
                "-q",
                "--no-pager",
                "-o",
                "cat",
                "-n",
                "40",
                &field,
            ])
            .filter(|o| o.ok)
            .and_then(|o| last_percent(&o.stdout))
    } else {
        None
    };
    // A run started by hand counts as the last run too, not only the timer's.
    let last = match (unix(&t[1]), started) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    JobState {
        next: unix(&t[0]),
        last,
        result: if running {
            String::new()
        } else {
            outcome(task, &r[0], &r[1])
        },
        running: running.then(|| started.unwrap_or(0)),
        progress,
    }
}

/// The last percentage in a job's output: "42%", "42.5%" (snapraid, scrub).
pub fn last_percent(text: &str) -> Option<String> {
    text.lines().rev().find_map(|l| {
        let i = l.rfind('%')?;
        let head = &l[..i];
        let start = head
            .rfind(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
            .map(|j| j + 1)
            .unwrap_or(0);
        let n = &head[start..];
        (!n.is_empty() && n.parse::<f64>().is_ok_and(|x| (0.0..=100.0).contains(&x)))
            .then(|| format!("{n}%"))
    })
}

#[derive(Serialize)]
struct Row {
    #[serde(flatten)]
    schedule: Schedule,
    commands: Vec<String>,
    /// installed, outdated (config changed; run apply), not applied
    state: &'static str,
    next: Option<i64>,
    last: Option<i64>,
    /// The last run in words: success, found warnings, exit-code N, ... (none: never
    /// ran or not applied).
    result: Option<String>,
    /// Running now: since when (unix), and the progress it last printed.
    running: Option<i64>,
    progress: Option<String>,
}

fn show(c: &Ctx, unit: &str, props: &[&str]) -> Vec<String> {
    let mut argv = vec!["systemctl", "show", "--timestamp=unix", unit];
    for p in props {
        argv.extend(["-p", p]);
    }
    let out = c.host.run(&argv).filter(|o| o.ok).map(|o| o.stdout);
    props
        .iter()
        .map(|p| {
            out.as_deref()
                .unwrap_or_default()
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{p}=")))
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// A run's result in words, from systemd's Result and the exit status. A check (or
/// scrub) that ran and found something is told apart from one that couldn't run:
/// "success"; "found warnings" / "found problems" / "found errors" (the job worked
/// and has news, see `bp check`); anything else is a failure ("couldn't check",
/// "exit-code 4", "timeout", ...).
pub fn outcome(task: &str, result: &str, status: &str) -> String {
    let code: i32 = status.trim().parse().unwrap_or(-1);
    match (result, task, code) {
        ("" | "success", ..) => result.to_string(),
        ("exit-code", "check", 1) => "found warnings".into(),
        ("exit-code", "check", 2) => "found problems".into(),
        ("exit-code", "check", 3) => "couldn't check".into(),
        ("exit-code", "scrub", 2) => "found errors".into(),
        ("exit-code", _, n) if n > 0 => format!("exit-code {n}"),
        (r, ..) => r.to_string(),
    }
}

/// Whether a result means the job ran and has findings (not a failure to run).
pub fn found_something(result: &str) -> bool {
    result.starts_with("found ")
}

/// `@1765767600` -> 1765767600.
fn unix(v: &str) -> Option<i64> {
    v.strip_prefix('@')?.parse().ok().filter(|t| *t > 0)
}

fn bp_path() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/usr/local/bin/bp".into())
}

fn read_config(c: &Ctx, path: &str) -> Result<Config, String> {
    match c.host.read(path) {
        Some(t) => load(&t),
        None => Ok(Config::default()),
    }
}

pub fn run(c: &Ctx, cmd: &ScheduleCmd, config: &str) -> Result<u8, String> {
    let cfg = read_config(c, config)?;
    let bp = bp_path();
    match cmd {
        ScheduleCmd::Ls => {
            let mut rows = vec![];
            for s in &cfg.schedules {
                let (service, timer) = units(s, &bp, config);
                let on_disk = (
                    c.host.read(&unit_path(&s.id, "service")),
                    c.host.read(&unit_path(&s.id, "timer")),
                );
                let state = match on_disk {
                    (None, _) | (_, None) => "not applied",
                    (Some(a), Some(b)) if a == service && b == timer => "installed",
                    _ => "outdated",
                };
                let j = job_state(c, &s.id, &s.task);
                rows.push(Row {
                    schedule: s.clone(),
                    commands: commands(s)
                        .iter()
                        .map(|a| format!("bp {}", a.join(" ")))
                        .collect(),
                    state,
                    next: j.next,
                    last: j.last,
                    result: Some(j.result).filter(|x| !x.is_empty() && state != "not applied"),
                    running: j.running,
                    progress: j.progress,
                });
            }
            let stale: Vec<String> = installed(c)
                .into_iter()
                .filter(|id| !cfg.schedules.iter().any(|s| &s.id == id))
                .collect();
            if c.json() {
                print_json(
                    json!({"version": JSON_VERSION, "config": config, "schedules": rows, "stale": stale}),
                );
                return Ok(0);
            }
            if rows.is_empty() {
                println!("    no schedules in {config}");
            } else {
                let now = crate::timeutil::now();
                let when = |t: Option<i64>| match t {
                    Some(t) if t >= now => format!("in {}", crate::timeutil::span(t - now)),
                    Some(t) => crate::timeutil::ago(now - t),
                    None => "-".into(),
                };
                let mut t = vec![
                    [
                        "ID", "TASK", "TARGET", "WHEN", "STATE", "NEXT", "LAST", "RESULT",
                    ]
                    .map(String::from)
                    .to_vec(),
                ];
                for r in &rows {
                    let s = &r.schedule;
                    t.push(vec![
                        s.id.clone(),
                        s.task.clone(),
                        target(s).unwrap_or("all").into(),
                        s.when.clone(),
                        r.state.into(),
                        when(r.next),
                        when(r.last),
                        match (r.running, &r.progress) {
                            (Some(_), Some(p)) => format!("running {p}"),
                            (Some(t), None) if t > 0 => {
                                format!("running, {}", crate::timeutil::span(now - t))
                            }
                            (Some(_), None) => "running".into(),
                            _ => r.result.clone().unwrap_or_else(|| "-".into()),
                        },
                    ]);
                }
                print!("{}", crate::render::indent(&crate::render::table(&t)));
            }
            if rows.iter().any(|r| r.state != "installed") || !stale.is_empty() {
                println!();
                println!("    the timers don't match the config; run `bp schedule apply`");
            }
            Ok(0)
        }
        ScheduleCmd::Apply => {
            if !c.exec.dry_run && !super::systemd_running(c.host) {
                return Err("systemd isn't running here, so there are no timers to write".into());
            }
            if c.host.has("systemd-analyze") {
                for s in &cfg.schedules {
                    let ok = c
                        .host
                        .run(&["systemd-analyze", "calendar", s.when.trim()])
                        .is_some_and(|o| o.ok);
                    if !ok {
                        return Err(format!(
                            "schedule {}: {:?} isn't a systemd calendar expression (see `man systemd.time`)",
                            s.id, s.when
                        ));
                    }
                }
            }
            let read = |p: &str| c.host.read(p);
            c.execute(&plan_apply(&cfg, &bp, config, &read, &installed(c)))
        }
        ScheduleCmd::Add(a) => {
            let p = plan_add(c, config, &bp, a)?;
            c.execute(&p)
        }
        ScheduleCmd::Remove { id } => {
            let mut f = crate::ask::Fill::new(c);
            let items = crate::ask::rows(
                cfg.schedules
                    .iter()
                    .map(|s| vec![s.id.clone(), s.task.clone(), s.when.clone()])
                    .collect(),
            );
            let id = f.pick(
                id,
                "schedule",
                &format!("schedules in {config}"),
                items,
                None,
            )?;
            f.done();
            c.execute(&plan_remove(c, config, &bp, &id)?)
        }
        ScheduleCmd::Log { id } => {
            let mut f = crate::ask::Fill::new(c);
            let items = crate::ask::rows(
                cfg.schedules
                    .iter()
                    .map(|s| vec![s.id.clone(), s.task.clone(), s.when.clone()])
                    .collect(),
            );
            let id = &f.pick(
                id,
                "schedule",
                &format!("schedules in {config}"),
                items,
                None,
            )?;
            f.done();
            let unit = format!("{PREFIX}{id}.service");
            let inv = show(c, &unit, &["InvocationID"]).remove(0);
            if inv.is_empty() {
                println!(
                    "{id} hasn't run since the last boot (journalctl -u {unit} for older runs)"
                );
                return Ok(0);
            }
            // Print what is there, then keep printing new lines while it runs.
            let field = format!("_SYSTEMD_INVOCATION_ID={inv}");
            let mut shown = 0;
            loop {
                let text = c
                    .host
                    .run_root(&["journalctl", "-q", "--no-pager", "-o", "cat", &field])
                    .filter(|o| o.ok)
                    .map(|o| o.stdout)
                    .unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                for l in lines.iter().skip(shown) {
                    println!("{l}");
                }
                shown = shown.max(lines.len());
                let active = show(c, &unit, &["ActiveState"]).remove(0);
                if !matches!(active.as_str(), "activating" | "active" | "reloading") {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            let task = cfg
                .schedules
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.task.clone())
                .unwrap_or_default();
            let st = show(c, &unit, &["Result", "ExecMainStatus"]);
            let r = outcome(&task, &st[0], &st[1]);
            println!(
                "done: {id} {}",
                if r == "success" { "ok".into() } else { r }
            );
            Ok(0)
        }
        ScheduleCmd::Run { id, no_wait } => {
            let mut f = crate::ask::Fill::new(c);
            let items = crate::ask::rows(
                cfg.schedules
                    .iter()
                    .map(|s| vec![s.id.clone(), s.task.clone(), s.when.clone()])
                    .collect(),
            );
            let id = &f.pick(
                id,
                "schedule",
                &format!("schedules in {config}"),
                items,
                None,
            )?;
            f.done();
            if !cfg.schedules.iter().any(|s| &s.id == id) {
                return Err(format!("no schedule {id} in {config}"));
            }
            if c.host.read(&unit_path(id, "service")).is_none() {
                return Err(format!(
                    "schedule {id} isn't applied yet; run `bp schedule apply`"
                ));
            }
            let unit = format!("{PREFIX}{id}.service");
            let mut p = Plan::new(format!("run schedule {id}"));
            if *no_wait {
                // The job runs on by itself (closing bp doesn't stop it).
                p.run(&["systemctl", "start", "--no-block", &unit]);
                p.notes.push(format!(
                    "started; bp schedule ls shows it running, bp schedule log {id} its output"
                ));
                return c.execute(&p);
            }
            p.run(&["systemctl", "start", &unit]);
            if c.json() || c.exec.dry_run {
                return c.execute(&p);
            }
            // Started here, not through the plan, so a job that ends badly still shows
            // its own output and what its result means, not only systemd's message.
            println!("$ systemctl start {unit}");
            let started = c.host.run_root(&["systemctl", "start", &unit]);
            if started.is_none() {
                return Err(format!("couldn't run systemctl start {unit}"));
            }
            let task = cfg
                .schedules
                .iter()
                .find(|s| &s.id == id)
                .map(|s| s.task.clone())
                .unwrap_or_default();
            let st = show(c, &unit, &["InvocationID", "Result", "ExecMainStatus"]);
            if !st[0].is_empty() {
                let field = format!("_SYSTEMD_INVOCATION_ID={}", st[0]);
                if let Some(j) = c
                    .host
                    .run_root(&["journalctl", "-q", "--no-pager", "-o", "cat", &field])
                    .filter(|o| o.ok)
                {
                    for l in j.stdout.lines() {
                        println!("  {l}");
                    }
                }
            }
            let result = outcome(&task, &st[1], &st[2]);
            let code: u8 = st[2].trim().parse().unwrap_or(1);
            match result.as_str() {
                "success" => {
                    println!("done: {id} ran");
                    Ok(0)
                }
                r if found_something(r) => {
                    println!("done: {id} ran and {r} (above)");
                    Ok(code)
                }
                r => Err(format!(
                    "{id} failed: {r} (whole log: journalctl -u {unit})"
                )),
            }
        }
    }
}

#[cfg(test)]
mod progress_tests {
    #[test]
    fn last_percent_of_output() {
        assert_eq!(
            super::last_percent("Syncing...\n 12%, 300 MB, 50 MB/s\n 47%, 900 MB\n").as_deref(),
            Some("47%")
        );
        assert_eq!(
            super::last_percent("scrub 12.5% done").as_deref(),
            Some("12.5%")
        );
        assert_eq!(super::last_percent("no numbers here"), None);
        assert_eq!(super::last_percent("minfreespace 4G, 300%"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CFG: &str = r#"{
      "version": 1,
      "schedules": [
        { "id": "snap-media", "task": "snapshot", "backend": "zfs", "target": "tank/media", "recursive": true,
          "when": "hourly", "keep": { "hourly": 24, "daily": 14 } },
        { "id": "health", "task": "check", "target": "all", "when": "*:0/15" }
      ]
    }"#;

    #[test]
    fn results_in_words() {
        assert_eq!(outcome("check", "success", "0"), "success");
        assert_eq!(outcome("check", "exit-code", "1"), "found warnings");
        assert_eq!(outcome("check", "exit-code", "2"), "found problems");
        assert_eq!(outcome("check", "exit-code", "3"), "couldn't check");
        assert_eq!(outcome("scrub", "exit-code", "2"), "found errors");
        assert_eq!(outcome("snapshot", "exit-code", "1"), "exit-code 1");
        assert_eq!(outcome("check", "timeout", "0"), "timeout");
        assert!(found_something("found warnings"));
        assert!(!found_something("couldn't check"));
    }

    #[test]
    fn config_and_units() {
        let cfg = load(CFG).unwrap();
        let (service, timer) = units(&cfg.schedules[0], "/usr/local/bin/bp", CONFIG);
        assert!(service.contains(
            "ExecStart=/usr/local/bin/bp --no-input --yes snapshot create zfs tank/media --label snap-media -r\n"
        ));
        assert!(service.contains(
            "ExecStart=/usr/local/bin/bp --no-input --yes snapshot prune zfs tank/media --label snap-media -r --keep-hourly 24 --keep-daily 14\n"
        ));
        assert!(timer.contains("OnCalendar=hourly\nPersistent=true\n"));
        let (service, _) = units(&cfg.schedules[1], "/usr/local/bin/bp", CONFIG);
        assert!(service.contains("ExecStart=/usr/local/bin/bp --no-input --yes check\n"));
        assert!(load(r#"{"schedules":[{"id":"x","task":"disk-check","when":"daily"}]}"#).is_err());
        let s = load(
            r#"{"schedules":[{"id":"sc","task":"scrub","target":"tank","when":"*-*-01 02:00"},
                                       {"id":"sa","task":"scrub","when":"monthly"}]}"#,
        )
        .unwrap();
        let (svc, _) = units(&s.schedules[0], "/bp", CONFIG);
        assert!(
            svc.contains("ExecStart=/bp --no-input --yes scrub tank --follow\n"),
            "{svc}"
        );
        let (svc, _) = units(&s.schedules[1], "/bp", CONFIG);
        assert!(
            svc.contains("ExecStart=/bp --no-input --yes scrub --all --follow\n"),
            "{svc}"
        );
        assert!(load(r#"{"schedules":[{"id":"a b","task":"check","when":"daily"}]}"#).is_err());
        assert!(load(r#"{"schedules":[{"id":"s","task":"snapshot","when":"daily"}]}"#).is_err());
        assert!(
            load(r#"{"schedules":[{"id":"s","task":"snapshot","target":"tank","when":"daily"}]}"#)
                .is_err(),
            "backend required"
        );
        assert_eq!(unit_word("a b\"c"), "\"a b\\\"c\"");
    }

    #[test]
    fn suggested_ids() {
        assert_eq!(suggest_id("scrub", Some("tank")), "scrub-tank");
        assert_eq!(suggest_id("scrub", Some("all")), "scrub-all");
        assert_eq!(
            suggest_id("snapshot", Some("/srv/data")),
            "snapshot-srv-data"
        );
        assert_eq!(suggest_id("snapraid-sync", None), "snapraid-sync");
    }

    #[test]
    fn snapraid_tasks() {
        let cfg = load(
            r#"{"schedules":[
              {"id":"sr-sync","task":"snapraid-sync","when":"daily","max_deleted":20},
              {"id":"sr-scrub","task":"snapraid-scrub","when":"Sun 05:00","percent":8,"fix":true}]}"#,
        )
        .unwrap();
        let (svc, _) = units(&cfg.schedules[0], "/bp", CONFIG);
        assert!(svc.contains("ExecStart=/bp --no-input --yes snapraid sync --max-deleted 20\n"));
        let (svc, _) = units(&cfg.schedules[1], "/bp", CONFIG);
        assert!(svc.contains(
            "ExecStart=/bp --no-input --yes snapraid sync\nExecStart=/bp --no-input --yes snapraid scrub --percent 8\nExecStart=/bp --no-input --yes snapraid fix --bad-blocks\n"
        ), "{svc}");
    }

    #[test]
    fn apply_plan() {
        let cfg = load(CFG).unwrap();
        let nothing = |_: &str| None;
        let p = plan_apply(&cfg, "/bp", CONFIG, &nothing, &["old".into()]);
        let text = p.render();
        assert!(text.contains("$ write /etc/systemd/system/blockplane-snap-media.timer"));
        assert!(text.contains("$ systemctl disable --now blockplane-old.timer"));
        assert!(text.contains("$ systemctl restart blockplane-health.timer"));
        assert!(p.action.contains("2 written, 1 removed"), "{}", p.action);
        // Everything already in place: nothing to do.
        let all = |path: &str| {
            cfg.schedules.iter().find_map(|s| {
                let (svc, tmr) = units(s, "/bp", CONFIG);
                if path == unit_path(&s.id, "service") {
                    Some(svc)
                } else if path == unit_path(&s.id, "timer") {
                    Some(tmr)
                } else {
                    None
                }
            })
        };
        let p = plan_apply(
            &cfg,
            "/bp",
            CONFIG,
            &all,
            &["health".into(), "snap-media".into()],
        );
        assert!(!p.changed, "{}", p.render());
    }
}
