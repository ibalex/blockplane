//! Running bp commands from inside `bp configure`, without leaving the screen: first a
//! preview (`bp --dry-run --json`), shown in a confirmation window (a typed name when
//! the plan erases data), then the real run with its output in a window as it comes,
//! and every command and line of output appended to a log file.
//!
//! Commands that ask for a passphrase themselves (LUKS) still need the terminal: for
//! those, bp configure steps aside while they run, as it says in the window.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};

use serde_json::Value;

/// `bp a b 'c d'`, as a person would type it.
pub fn shown(cmd: &[String]) -> String {
    format!(
        "bp {}",
        cmd.iter()
            .map(|a| crate::plan::quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// What one command would do, read from its dry run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Preview {
    /// The command as it will run (with `-r` added when the preview showed it holds
    /// volumes: the window lists them and asks for the typed name instead).
    pub cmd: Vec<String>,
    /// The plan in words (or the error).
    pub text: Vec<String>,
    /// The dry run worked.
    pub ok: bool,
    /// It erases data: confirm by typing this word.
    pub word: Option<String>,
    /// It asks for a passphrase on the terminal.
    pub tty: bool,
}

/// Commands that read a passphrase on the terminal themselves.
pub fn needs_tty(cmd: &[String]) -> bool {
    let w: Vec<&str> = cmd.iter().map(String::as_str).collect();
    matches!(w.as_slice(), ["luks", "open", ..])
        || (matches!(w.as_slice(), ["luks", "format", ..]) && !w.contains(&"--no-passphrase"))
        || matches!(w.as_slice(), ["luks", "key", "create", ..])
}

/// The plan JSON as lines, like `--dry-run` prints them.
pub fn plan_text(p: &Value) -> (Vec<String>, Option<String>, bool) {
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let list = |k: &str| p[k].as_array().cloned().unwrap_or_default();
    let mut out = vec![];
    let action = s(&p["action"]);
    if p["changed"] == Value::Bool(false) {
        out.push(format!("{action}: nothing to do, already as asked"));
        return (out, None, false);
    }
    out.push(action);
    for w in list("warnings") {
        out.push(format!("  warning: {}", s(&w)));
    }
    let destroys = list("destroys");
    for d in &destroys {
        let d = s(d);
        match d.strip_prefix("  ") {
            Some(item) => out.push(format!("          {item}")),
            None => out.push(format!("  erases: {d}")),
        }
    }
    for n in list("notes") {
        out.push(format!("  note: {}", s(&n)));
    }
    let mut tty = false;
    for st in list("steps") {
        let t = s(&st["type"]);
        let line = match st["argv"].as_array() {
            Some(a) => {
                tty |= t == "prompt";
                a.iter()
                    .map(|x| crate::plan::quote(x.as_str().unwrap_or("")))
                    .collect::<Vec<_>>()
                    .join(" ")
            }
            None => {
                let path = s(&st["path"]);
                match t.as_str() {
                    "mkdir" => format!("mkdir -p {path}"),
                    "append_line" => format!("add to {path}: {}", s(&st["line"])),
                    "remove_lines" => format!("remove lines with {} from {path}", s(&st["field"])),
                    "write_file" => format!("write {path}"),
                    _ if path.is_empty() => t.replace('_', " "),
                    _ => format!("{} {path}", t.replace('_', " ")),
                }
            }
        };
        out.push(format!("  $ {line}"));
    }
    let word = if destroys.is_empty() {
        None
    } else {
        Some(
            p["confirm_word"]
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| "yes".into()),
        )
    };
    (out, word, tty)
}

/// Dry-run one command (no terminal, JSON) and read what it would do.
pub fn preview(bp: &str, cmd: &[String]) -> Preview {
    let once = |cmd: &[String]| {
        let mut argv = vec![
            "--dry-run".to_string(),
            "--json".into(),
            "--no-input".into(),
        ];
        argv.extend(cmd.iter().cloned());
        Command::new(bp).args(&argv).stdin(Stdio::null()).output()
    };
    let mut cmd = cmd.to_vec();
    let mut out = once(&cmd);
    // A destroy refuses to take the volumes on it along without a terminal; here the
    // window lists them and asks for the typed name, so ask for them by flag.
    if let Ok(o) = &out {
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        // Same for a wipe of a mounted disk: the window names the mounts it unmounts
        // and the typed name confirms them.
        if !o.status.success() && said.contains("--recursive") {
            cmd.push("-r".into());
            out = once(&cmd);
        } else if !o.status.success()
            && said.contains("add --unmount")
            && cmd.get(..2) == Some(&["disk".to_string(), "wipe".to_string()])
        {
            cmd.push("--unmount".into());
            out = once(&cmd);
        }
    }
    let mut p = Preview {
        tty: needs_tty(&cmd),
        cmd,
        ..Default::default()
    };
    match out {
        Err(e) => p.text = vec![format!("could not run bp: {e}")],
        Ok(o) => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            let stderr = String::from_utf8_lossy(&o.stderr);
            // bp repair: its diagnosis, and whether there is anything to run.
            if let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) {
                if let Some(r) = v.get("repair").filter(|r| r.is_object()) {
                    p.text = r["lines"]
                        .as_array()
                        .map(|l| {
                            l.iter()
                                .filter_map(|x| x.as_str())
                                .map(String::from)
                                .collect()
                        })
                        .unwrap_or_default();
                    p.ok = r["runnable"].as_bool().unwrap_or(false);
                    p.word = r["confirm_word"].as_str().map(String::from);
                    return p;
                }
            }
            if !o.status.success() {
                // With --json, bp's error is a JSON line: show its message.
                p.text = stderr
                    .lines()
                    .chain(stdout.lines())
                    .filter(|l| !l.trim().is_empty())
                    .map(|l| match serde_json::from_str::<Value>(l) {
                        Ok(v) if v["message"].is_string() => {
                            v["message"].as_str().unwrap_or("").to_string()
                        }
                        _ => l.to_string(),
                    })
                    .collect();
                if p.text.is_empty() {
                    p.text.push(format!("it stopped ({})", o.status));
                }
                return p;
            }
            p.ok = true;
            match serde_json::from_str::<Value>(stdout.trim()) {
                Ok(v) if v["plan"].is_object() => {
                    let (text, word, tty) = plan_text(&v["plan"]);
                    p.text = text;
                    p.word = word;
                    p.tty |= tty;
                }
                _ => p.text = vec!["(it shows no preview; it reads or starts something)".into()],
            }
        }
    }
    p
}

/// What `bp configure` waits for y (or a typed name) on.
#[derive(Debug, Clone, Default)]
pub struct Confirm {
    pub what: String,
    pub previews: Vec<Preview>,
    pub typed: String,
    pub scroll: u16,
    /// Show each command's whole plan (Tab), not only what matters to say yes.
    pub details: bool,
    /// The window's title: the action alone ("Wipe"); `what` names the item too and
    /// goes on the bottom line and in the log.
    pub title: String,
    /// Questions asked one after another, y to each, instead of one y or a typed name.
    /// They say what is lost, so the plan's warning and erases lines aren't repeated.
    pub asks: Vec<String>,
    /// How many of them were answered yes.
    pub asked: usize,
    /// Enter alone means yes ("Confirm [YES|NO]"), and no opens this instead: its
    /// command and question (Act::Either).
    pub default_yes: bool,
    pub on_no: Option<super::tree::Branch>,
}

/// The lines of a preview worth reading before saying yes: warnings, what is erased,
/// bp repair's steps and verdicts.
fn short(text: &[String]) -> Vec<String> {
    text.iter()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("warning:")
                || t.starts_with("erases:")
                || l.starts_with("          ")
                || t.split_once(". ")
                    .is_some_and(|(n, _)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
                || t.starts_with("bp can't fix")
                || t.starts_with("Nothing to repair")
                || t.contains("is running; let it finish")
                || t.ends_with("nothing to do, already as asked")
        })
        .cloned()
        .collect()
}

/// Commands that destroy something inside an array (a volume, dataset, subvolume,
/// zvol, LV or snapshot): asked with yes/no, not by typing the name; whole disks
/// and arrays still take the typed name (names too long to type).
fn inside_an_array(cmd: &[String]) -> bool {
    let c: Vec<&str> = cmd.iter().map(String::as_str).collect();
    matches!(
        c.as_slice(),
        ["zfs", "dataset", "destroy", ..]
            | ["zfs", "volume", "destroy", ..]
            | ["btrfs", "subvolume", "delete", ..]
            | ["lvm", "lv", "remove", ..]
            | ["snapshot", "destroy", ..]
            | ["snapshot", "rollback", ..]
    )
}

impl Confirm {
    /// A destroy inside an array: its question, naming the item and what goes with
    /// it ("Destroy tank/media and everything on it? It also destroys 3 snapshots.").
    pub fn soft_question(&self) -> Option<String> {
        if !self.asks.is_empty() {
            return None;
        }
        let p = self
            .previews
            .iter()
            .find(|p| p.ok && p.word.is_some() && inside_an_array(&p.cmd))?;
        if self
            .previews
            .iter()
            .any(|q| q.word.is_some() && !inside_an_array(&q.cmd))
        {
            return None;
        }
        let name = p.word.as_deref()?;
        let mut q = if p.cmd.first().is_some_and(|c| c == "snapshot") {
            format!(
                "Destroy {}?",
                p.cmd.get(3).map(String::as_str).unwrap_or(name)
            )
        } else {
            format!("Destroy {name} and everything on it?")
        };
        // guard_contents' summary line: "erases: 3 snapshots, 1 dataset:".
        if let Some(more) = p.text.iter().find_map(|l| {
            l.trim_start()
                .strip_prefix("erases: ")
                .and_then(|x| x.strip_suffix(':'))
        }) {
            q.push_str(&format!(" It also destroys {more}."));
        }
        Some(q)
    }

    /// The question now asked, if it is a question (not a typed name).
    pub fn question(&self) -> Option<String> {
        self.asks
            .get(self.asked)
            .cloned()
            .or_else(|| self.soft_question())
    }

    /// What answers yes: `destroy` when the question starts with "Destroy"
    /// ("yes" turns into a reflex), otherwise `yes`.
    pub fn yes_word(&self) -> &'static str {
        if self.question().is_some_and(|q| q.starts_with("Destroy")) {
            "destroy"
        } else {
            "yes"
        }
    }

    /// The word to type, if any command erases data (the first such word).
    pub fn word(&self) -> Option<&str> {
        if !self.asks.is_empty() || self.soft_question().is_some() {
            return None;
        }
        self.previews.iter().find_map(|p| p.word.as_deref())
    }

    /// Whether it can run at all: the first command's preview must work (later ones
    /// may depend on the ones before, so they are checked again when they run).
    pub fn runnable(&self) -> bool {
        self.previews.first().is_some_and(|p| p.ok)
    }

    pub fn tty(&self) -> bool {
        self.previews.iter().any(|p| p.tty)
    }

    pub fn cmds(&self) -> Vec<Vec<String>> {
        self.previews.iter().map(|p| p.cmd.clone()).collect()
    }

    /// The window's lines.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![];
        for (i, p) in self.previews.iter().enumerate() {
            if !self.details && !self.asks.is_empty() && p.ok {
                out.push(shown(&p.cmd));
                continue;
            }
            if !self.details {
                out.push(shown(&p.cmd));
                if !p.ok && i == 0 {
                    out.extend(p.text.iter().map(|l| format!("  {}", l.trim_start())));
                } else if p.ok {
                    // The question says the item is erased: not said twice. A destroy
                    // inside an array names it in its question, so its own line goes
                    // too; the summary and the list of what goes with it stay.
                    let soft = self.soft_question().is_some() && inside_an_array(&p.cmd);
                    let w = p.word.clone().unwrap_or_default();
                    // The item is always the plan's first erases line.
                    let first = short(&p.text)
                        .iter()
                        .map(|l| l.trim_start().to_string())
                        .find(|l| l.starts_with("erases: "));
                    let said = |l: &str| {
                        (!w.is_empty() && l.starts_with(&format!("erases: everything on {w}")))
                            || (soft && Some(l) == first.as_deref() && !l.ends_with(':'))
                    };
                    out.extend(
                        short(&p.text)
                            .iter()
                            .map(|l| l.trim_start())
                            .filter(|l| !said(l))
                            .map(|l| format!("  {l}")),
                    );
                }
                continue;
            }
            if i > 0 {
                out.push(String::new());
            }
            out.push(shown(&p.cmd));
            if !p.ok && i > 0 {
                out.push("  (can't check it before the commands above run; checked then)".into());
                out.extend(p.text.iter().map(|l| format!("  {l}")));
            } else if !p.ok {
                out.push("  bp refuses:".into());
                out.extend(p.text.iter().map(|l| format!("  {l}")));
            } else {
                out.extend(p.text.iter().map(|l| format!("  {l}")));
            }
        }
        out
    }
}

enum Msg {
    Line(String),
    /// A command ended: did it work.
    Ended(bool),
}

/// Commands running (or done) in the output window.
pub struct Job {
    pub what: String,
    pub cmds: Vec<Vec<String>>,
    /// Commands that worked so far.
    pub ok: usize,
    /// None while running; then whether all worked.
    pub done: Option<bool>,
    pub lines: Vec<String>,
    /// Lines scrolled up from the bottom.
    pub back: u16,
    pub log: Option<PathBuf>,
    /// When it started (unix time).
    pub started: i64,
    rx: Option<Receiver<Msg>>,
    file: Option<std::fs::File>,
}

/// Where bp configure writes what it ran: /var/log/blockplane as root, else
/// $XDG_STATE_HOME/blockplane (~/.local/state/blockplane).
pub fn log_path() -> Option<PathBuf> {
    let root = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|u| u == "0"))
        })
        .unwrap_or(false);
    let dir = if root {
        PathBuf::from("/var/log/blockplane")
    } else if let Some(s) = std::env::var_os("XDG_STATE_HOME").filter(|s| !s.is_empty()) {
        PathBuf::from(s).join("blockplane")
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".local/state/blockplane")
    };
    Some(dir.join("configure.log"))
}

fn open_log(p: &PathBuf) -> Option<std::fs::File> {
    std::fs::create_dir_all(p.parent()?).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .ok()
}

impl Job {
    /// A job that runs nothing (tests, and the screens before anything ran).
    pub fn new(what: String, cmds: Vec<Vec<String>>) -> Job {
        Job {
            what,
            cmds,
            ok: 0,
            done: None,
            lines: vec![],
            back: 0,
            log: None,
            started: crate::timeutil::now(),
            rx: None,
            file: None,
        }
    }

    /// Start running `cmds` one after another (stopping at the first that fails), each
    /// as `bp FLAGS CMD` with no terminal. Output comes in through `poll`.
    pub fn start(bp: &str, what: String, cmds: Vec<Vec<String>>, flags: Vec<String>) -> Job {
        let mut j = Job::new(what, cmds.clone());
        j.log = log_path();
        j.file = j.log.as_ref().and_then(open_log);
        let stamp = crate::timeutil::rfc3339(crate::timeutil::now());
        j.write(&format!("\n# {stamp} bp configure: {}", j.what));
        let (tx, rx) = channel();
        j.rx = Some(rx);
        let bp = bp.to_string();
        std::thread::spawn(move || {
            for cmd in cmds {
                let mut argv = flags.clone();
                argv.extend(cmd.iter().cloned());
                let _ = tx.send(Msg::Line(format!("$ {}", shown(&argv))));
                let ok = run_one(&bp, &argv, &tx);
                let _ = tx.send(Msg::Ended(ok));
                if !ok {
                    break;
                }
            }
        });
        j
    }

    /// Add lines to the log (commands run on the terminal, outside the window).
    pub fn note(&mut self, text: &str) {
        if self.file.is_none() {
            self.log = log_path();
            self.file = self.log.as_ref().and_then(open_log);
            let stamp = crate::timeutil::rfc3339(crate::timeutil::now());
            self.write(&format!("\n# {stamp} bp configure: {}", self.what));
        }
        for l in text.lines() {
            self.write(l);
        }
    }

    fn write(&mut self, line: &str) {
        if let Some(f) = &mut self.file {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Take in what came since the last call. True when something changed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.rx else {
            return false;
        };
        let mut got = vec![];
        let mut gone = false;
        loop {
            match rx.try_recv() {
                Ok(m) => got.push(m),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    gone = true;
                    break;
                }
            }
        }
        let changed = !got.is_empty() || gone;
        for m in got {
            match m {
                Msg::Line(l) => {
                    self.write(&l);
                    self.lines.push(l);
                }
                Msg::Ended(true) => self.ok += 1,
                Msg::Ended(false) => {}
            }
        }
        if gone {
            self.rx = None;
            let all = self.ok == self.cmds.len();
            self.done = Some(all);
            let end = if all {
                format!("done: {} command(s) worked", self.ok)
            } else {
                format!(
                    "stopped: command {} of {} failed; nothing after it ran",
                    self.ok + 1,
                    self.cmds.len()
                )
            };
            self.write(&format!("# {end}"));
            self.lines.push(String::new());
            self.lines.push(end);
        }
        changed
    }
}

/// Run one command, its stdout and stderr lines sent as they come. Did it work.
fn run_one(bp: &str, argv: &[String], tx: &Sender<Msg>) -> bool {
    let child = Command::new(bp)
        .args(argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Msg::Line(format!("could not run bp: {e}")));
            return false;
        }
    };
    let err = child.stderr.take().map(|s| {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(s).lines().map_while(Result::ok) {
                let _ = tx.send(Msg::Line(l));
            }
        })
    });
    if let Some(s) = child.stdout.take() {
        // Progress bars redraw with \r: keep only the latest part of such a line.
        for l in BufReader::new(s).lines().map_while(Result::ok) {
            let l = l.rsplit('\r').next().unwrap_or("").to_string();
            let _ = tx.send(Msg::Line(l));
        }
    }
    if let Some(h) = err {
        let _ = h.join();
    }
    match child.wait() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            let _ = tx.send(Msg::Line(format!("(exit {})", s.code().unwrap_or(-1))));
            false
        }
        Err(e) => {
            let _ = tx.send(Msg::Line(format!("could not wait for bp: {e}")));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn confirm_shows_only_what_matters() {
        let p = json!({"action": "destroy zfs pool tank", "changed": true,
            "warnings": ["sdb is slow"], "destroys": ["everything on tank", "  tank/media 1.0T"],
            "notes": ["a long note nobody needs to read"],
            "steps": [{"type": "run", "argv": ["zpool", "destroy", "tank"]}]});
        let (text, word, _) = plan_text(&p);
        let mut cf = Confirm {
            what: "destroy tank".into(),
            previews: vec![Preview {
                cmd: vec!["zfs".into(), "pool".into(), "destroy".into(), "tank".into()],
                text,
                ok: true,
                word,
                tty: false,
            }],
            ..Default::default()
        };
        assert_eq!(
            cf.lines(),
            [
                "bp zfs pool destroy tank",
                "  warning: sdb is slow",
                "  erases: everything on tank",
                "  tank/media 1.0T"
            ]
        );
        cf.details = true;
        let all = cf.lines().join("\n");
        assert!(
            all.contains("a long note") && all.contains("$ zpool destroy tank"),
            "{all}"
        );
    }

    #[test]
    fn plan_text_and_word() {
        let p = json!({
            "action": "destroy zfs pool tank",
            "changed": true,
            "warnings": [],
            "destroys": ["2 datasets, 1.2T:", "  tank/a"],
            "confirm_word": "tank",
            "steps": [{"type": "run", "argv": ["zpool", "destroy", "tank"]},
                      {"type": "remove_lines", "path": "/etc/fstab", "field": "tank"}]
        });
        let (t, w, tty) = plan_text(&p);
        assert_eq!(w.as_deref(), Some("tank"));
        assert!(!tty);
        assert_eq!(t[1], "  erases: 2 datasets, 1.2T:");
        assert_eq!(t[2], "          tank/a");
        assert_eq!(t[3], "  $ zpool destroy tank");
        assert!(t[4].contains("/etc/fstab"));
        let safe = json!({"action": "scrub", "changed": true,
            "steps": [{"type": "prompt", "argv": ["cryptsetup", "open"]}]});
        let (_, w, tty) = plan_text(&safe);
        assert_eq!(w, None);
        assert!(tty);
    }

    #[test]
    fn passphrase_commands_need_the_terminal() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(needs_tty(&v(&["luks", "open", "--all"])));
        assert!(needs_tty(&v(&["luks", "format", "sdb"])));
        assert!(!needs_tty(&v(&[
            "luks",
            "format",
            "sdb",
            "--no-passphrase"
        ])));
        assert!(!needs_tty(&v(&["zfs", "pool", "destroy", "tank"])));
    }
}
