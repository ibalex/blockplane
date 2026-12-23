//! Changes as data: every command that changes the machine first builds a [`Plan`]
//! (the exact commands and file edits), which `--dry-run` prints and the executor runs.

use std::io::{BufRead, IsTerminal, Write};

use serde::Serialize;
use serde_json::json;

use crate::host::Host;
use crate::model::JSON_VERSION;

/// One step of a plan.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Step {
    /// Run a command as root.
    Run { argv: Vec<String> },
    /// Run a command as root on the terminal, so it can ask for a passphrase itself
    /// (bp never sees or stores it).
    Prompt { argv: Vec<String> },
    /// Run a long command as root with its own output shown as it goes (progress).
    Live { argv: Vec<String> },
    /// Create a directory (and its parents) if it doesn't exist.
    Mkdir { path: String },
    /// Add a line to a file unless the file already has it.
    AppendLine { path: String, line: String },
    /// Remove the lines of a file whose fields include `field` (a whole
    /// whitespace-separated word, such as `UUID=...` or a mount point).
    RemoveLines { path: String, field: String },
    /// Turn lines with this field into comments marked `#bp-unmounted ` (`off`), or
    /// back into live lines (not `off`): an unmount that bp can undo exactly.
    CommentLines {
        path: String,
        field: String,
        off: bool,
    },
    /// Move a volume's mount from `from` to `to`: unmount it (when `mounted`), point
    /// its /etc/fstab line (live or commented by bp) at `to` and make it live, mount.
    /// If the new mount fails, the old line comes back and it is mounted where it was.
    MoveMount {
        from: String,
        to: String,
        mounted: bool,
    },
    /// Add the output of a command to a file (`mdadm --detail --brief`), skipping
    /// lines the file already has.
    AppendOutput { path: String, argv: Vec<String> },
    /// Replace a file's whole content (a generated systemd unit).
    WriteFile { path: String, content: String },
}

impl Step {
    pub fn run<S: AsRef<str>>(argv: &[S]) -> Step {
        Step::Run {
            argv: argv.iter().map(|s| s.as_ref().to_string()).collect(),
        }
    }

    /// How the step reads in a preview.
    pub fn describe(&self) -> String {
        match self {
            Step::Run { argv } => argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
            Step::Live { argv } => argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" "),
            Step::Prompt { argv } => format!(
                "{}   (asks on the terminal)",
                argv.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
            ),
            Step::Mkdir { path } => format!("mkdir -p {}", quote(path)),
            Step::AppendLine { path, line } => format!("add to {path}: {line}"),
            Step::RemoveLines { path, field } => format!("remove from {path}: lines with {field}"),
            Step::MoveMount { from, to, mounted } => format!(
                "{}point its /etc/fstab line at {to}, mount {to}   (put back at {from} if that fails)",
                if *mounted {
                    format!("umount {from}, ")
                } else {
                    String::new()
                }
            ),
            Step::CommentLines { path, field, off } => {
                if *off {
                    format!(
                        "comment out in {path} (kept for bp volume mount): the line for {field}"
                    )
                } else {
                    format!("restore in {path}: the line for {field}")
                }
            }
            Step::AppendOutput { path, argv } => {
                format!("add to {path}: output of `{}`", argv.join(" "))
            }
            Step::WriteFile { path, .. } => format!("write {path}"),
        }
    }
}

/// Quote a word for display the way a shell would need it.
pub(crate) fn quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@+%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// What a command would do.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    /// One line: `create zfs pool tank (mirror, 2 disks)`.
    pub action: String,
    /// False when everything is already as asked (nothing to run).
    pub changed: bool,
    pub steps: Vec<Step>,
    pub warnings: Vec<String>,
    /// What is erased or lost, for the confirmation. Empty for safe changes.
    pub destroys: Vec<String>,
    /// The word to type at the confirmation prompt (an array name), when the change
    /// destroys data.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm_word: Option<String>,
    /// Pointers to other commands, shown with the preview and the confirmation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

impl Plan {
    pub fn new(action: impl Into<String>) -> Plan {
        Plan {
            action: action.into(),
            changed: true,
            ..Default::default()
        }
    }

    /// Nothing to do: the thing exists exactly as asked.
    pub fn unchanged(action: impl Into<String>) -> Plan {
        Plan {
            action: action.into(),
            changed: false,
            ..Default::default()
        }
    }

    pub fn run<S: AsRef<str>>(&mut self, argv: &[S]) -> &mut Self {
        self.steps.push(Step::run(argv));
        self
    }

    pub fn push(&mut self, s: Step) -> &mut Self {
        self.steps.push(s);
        self
    }

    pub fn warn(&mut self, w: impl Into<String>) -> &mut Self {
        self.warnings.push(w.into());
        self
    }

    /// Text preview, as `--dry-run` prints it.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if !self.changed {
            out.push_str(&format!(
                "{}: nothing to do, already as asked\n",
                self.action
            ));
            return out;
        }
        out.push_str(&format!("{}\n", self.action));
        for w in &self.warnings {
            out.push_str(&format!("  warning: {w}\n"));
        }
        for d in &self.destroys {
            // Indented entries list what a summary line above them covers.
            match d.strip_prefix("  ") {
                Some(item) => out.push_str(&format!("          {item}\n")),
                None => out.push_str(&format!("  erases: {d}\n")),
            }
        }
        for n in &self.notes {
            out.push_str(&format!("  note: {n}\n"));
        }
        for s in &self.steps {
            out.push_str(&format!("  $ {}\n", s.describe()));
            if let Step::WriteFile { content, .. } = s {
                for l in content.lines() {
                    out.push_str(&format!("      | {l}\n"));
                }
            }
        }
        out
    }
}

/// How to run a plan.
pub struct Exec {
    pub dry_run: bool,
    pub yes: bool,
    pub json: bool,
    pub no_input: bool,
}

/// Preview, confirm and run a plan. Returns the exit code.
pub fn execute(host: &dyn Host, plan: &Plan, x: &Exec) -> Result<u8, String> {
    if x.dry_run || !plan.changed {
        if x.json {
            print_json(json!({"version": JSON_VERSION, "dry_run": x.dry_run, "plan": plan}));
        } else {
            print!("{}", plan.render());
        }
        return Ok(0);
    }
    if !plan.destroys.is_empty() && !x.yes {
        confirm(plan, x)?;
    } else if !x.json {
        for w in &plan.warnings {
            eprintln!("warning: {w}");
        }
        for n in &plan.notes {
            eprintln!("note: {n}");
        }
    }
    let mut done: Vec<&Step> = vec![];
    for s in &plan.steps {
        if !x.json {
            println!("$ {}", s.describe());
        }
        if let Err(e) = apply(host, s) {
            let msg = if done.is_empty() {
                format!("{}: {e}", s.describe())
            } else {
                format!(
                    "{}: {e}\n(the {} step(s) before it ran; nothing was undone)",
                    s.describe(),
                    done.len()
                )
            };
            return Err(msg);
        }
        done.push(s);
    }
    settle(host, plan);
    if x.json {
        print_json(
            json!({"version": JSON_VERSION, "type": "result", "changed": true, "plan": plan}),
        );
    } else {
        println!("done: {}", plan.action);
    }
    Ok(0)
}

/// Programs that write or erase disk signatures (filesystems, RAID and LUKS headers,
/// partition tables).
const SIGNATURE_TOOLS: &[&str] = &[
    "wipefs",
    "sfdisk",
    "sgdisk",
    "parted",
    "zpool",
    "mdadm",
    "cryptsetup",
    "pvcreate",
    "pvremove",
    "vgcreate",
    "vgremove",
    "lvcreate",
    "lvremove",
    "btrfs",
];

/// After a plan that changed disk signatures, wait for udev to catch up, so the next
/// command (a script's next line) doesn't read the old labels from lsblk and think
/// the erased filesystem is still there. Quiet and best effort.
fn settle(host: &dyn Host, plan: &Plan) {
    let touched = plan.steps.iter().any(|s| match s {
        Step::Run { argv } | Step::Live { argv } | Step::Prompt { argv } => {
            argv.first().is_some_and(|p| {
                let p = p.rsplit('/').next().unwrap_or(p);
                SIGNATURE_TOOLS.contains(&p) || p.starts_with("mkfs")
            })
        }
        _ => false,
    });
    if touched && host.has("udevadm") {
        let _ = host.run_root(&["udevadm", "settle", "--timeout=10"]);
    }
}

fn confirm(plan: &Plan, x: &Exec) -> Result<(), String> {
    let interactive = !x.json && !x.no_input && std::io::stdin().is_terminal();
    if !interactive {
        return Err(format!(
            "{} erases {}; add --yes to confirm (or --dry-run to preview)",
            plan.action,
            plan.destroys.join(", ")
        ));
    }
    eprint!("{}", plan.render());
    let word = plan.confirm_word.as_deref().unwrap_or("yes");
    eprint!("This erases the data above. Type {word} to continue: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.trim() == word {
        Ok(())
    } else {
        Err("not confirmed; nothing changed".into())
    }
}

/// Run one step.
pub fn apply(host: &dyn Host, s: &Step) -> Result<(), String> {
    match s {
        Step::Run { argv } => run(host, argv).map(|_| ()),
        Step::Prompt { argv } | Step::Live { argv } => {
            let v: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
            match host.run_tty(&v) {
                Some(true) => Ok(()),
                Some(false) => Err("failed".into()),
                None => Err(format!("{} is not installed (see `bp doctor`)", argv[0])),
            }
        }
        Step::Mkdir { path } => run(host, &["mkdir".into(), "-p".into(), path.clone()]).map(|_| ()),
        Step::AppendLine { path, line } => {
            let old = host.read(path).unwrap_or_default();
            if old.lines().any(|l| l.trim() == line.trim()) {
                return Ok(());
            }
            host.write_file(path, &append(&old, line))
        }
        Step::RemoveLines { path, field } => {
            let Some(old) = host.read(path) else {
                return Ok(());
            };
            let new = remove_lines(&old, field);
            if new == old {
                return Ok(());
            }
            host.write_file(path, &new)
        }
        Step::MoveMount { from, to, mounted } => {
            let old = host.read("/etc/fstab").unwrap_or_default();
            if *mounted {
                run(host, &["umount".into(), from.clone()])?;
            }
            let new = move_mount_line(&old, from, to);
            host.write_file("/etc/fstab", &new)?;
            let mounted_new = run(host, &["mkdir".into(), "-p".into(), to.clone()])
                .and_then(|_| run(host, &["mount".into(), to.clone()]));
            if let Err(e) = mounted_new {
                // Put it back as it was.
                let _ = host.write_file("/etc/fstab", &old);
                if *mounted {
                    let _ = run(host, &["mount".into(), from.clone()]);
                }
                return Err(format!("{e}; put back at {from}"));
            }
            Ok(())
        }
        Step::CommentLines { path, field, off } => {
            let Some(old) = host.read(path) else {
                return Ok(());
            };
            let new = comment_lines(&old, field, *off);
            if new == old {
                return Ok(());
            }
            host.write_file(path, &new)
        }
        Step::AppendOutput { path, argv } => {
            let out = run(host, argv)?;
            let mut text = host.read(path).unwrap_or_default();
            for l in out.lines().filter(|l| !l.trim().is_empty()) {
                if !text.lines().any(|x| x.trim() == l.trim()) {
                    text = append(&text, l);
                }
            }
            host.write_file(path, &text)
        }
        Step::WriteFile { path, content } => host.write_file(path, content),
    }
}

fn run(host: &dyn Host, argv: &[String]) -> Result<String, String> {
    let v: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
    let out = host
        .run_change(&v)
        .ok_or_else(|| format!("{} is not installed (see `bp doctor`)", argv[0]))?;
    if out.ok {
        Ok(out.stdout)
    } else {
        let msg = if out.stderr.trim().is_empty() {
            out.stdout.trim()
        } else {
            out.stderr.trim()
        };
        Err(if msg.is_empty() {
            "failed".into()
        } else {
            msg.to_string()
        })
    }
}

fn append(old: &str, line: &str) -> String {
    let mut s = old.to_string();
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s.push_str(line);
    s.push('\n');
    s
}

pub(crate) const UNMOUNTED: &str = "#bp-unmounted ";

/// Which volume an fstab line mounts: its source and, for Btrfs, its subvolume.
pub(crate) fn fstab_key(body: &str) -> Option<(String, String)> {
    let f: Vec<&str> = body.split_whitespace().collect();
    let sub = f
        .get(3)
        .and_then(|o| o.split(',').find_map(|x| x.strip_prefix("subvol=")))
        .map(|s| s.trim_matches('/').to_string())
        .unwrap_or_default();
    Some((f.first()?.to_string(), sub))
}

/// The fstab line mounting at `from` (live, or commented by `bp volume unmount`),
/// live again and pointing at `to`. A volume keeps one line: other lines for the
/// same volume that bp commented out earlier go (comments bp didn't write stay).
pub(crate) fn move_mount_line(old: &str, from: &str, to: &str) -> String {
    fn at<'a>(l: &'a str, from: &str) -> Option<&'a str> {
        let b = l.strip_prefix(UNMOUNTED).unwrap_or(l);
        (!b.trim_start().starts_with('#') && b.split_whitespace().nth(1) == Some(from)).then_some(b)
    }
    // The live line wins over a commented one for the same path.
    let pick = old
        .lines()
        .position(|l| !l.starts_with(UNMOUNTED) && at(l, from).is_some())
        .or_else(|| old.lines().position(|l| at(l, from).is_some()));
    let Some(pick) = pick else {
        return old.to_string();
    };
    let body = at(old.lines().nth(pick).unwrap_or_default(), from).unwrap_or_default();
    let key = fstab_key(body);
    let mut out = String::new();
    for (i, l) in old.lines().enumerate() {
        if i == pick {
            let mut g: Vec<String> = body.split_whitespace().map(String::from).collect();
            g[1] = to.to_string();
            out.push_str(&g.join(" "));
        } else if l
            .strip_prefix(UNMOUNTED)
            .is_some_and(|r| fstab_key(r) == key)
        {
            continue;
        } else {
            out.push_str(l);
        }
        out.push('\n');
    }
    out
}

fn comment_lines(old: &str, field: &str, off: bool) -> String {
    let mut out = String::new();
    for l in old.lines() {
        let has = |x: &str| x.split_whitespace().any(|w| w == field);
        if off && !l.trim_start().starts_with('#') && has(l) {
            out.push_str(UNMOUNTED);
            out.push_str(l);
        } else if let Some(rest) = l.strip_prefix(UNMOUNTED).filter(|r| !off && has(r)) {
            out.push_str(rest);
        } else {
            out.push_str(l);
        }
        out.push('\n');
    }
    out
}

fn remove_lines(old: &str, field: &str) -> String {
    let mut out = String::new();
    for l in old.lines() {
        let comment = l.trim_start().starts_with('#');
        if !comment && l.split_whitespace().any(|w| w == field) {
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn print_json(v: serde_json::Value) {
    println!("{}", serde_json::to_string_pretty(&v).unwrap());
}

#[cfg(test)]
pub mod testing {
    //! A host that records changes instead of making them.
    use std::cell::RefCell;
    use std::collections::HashMap;

    use crate::host::{CmdOut, Host};

    #[derive(Default)]
    pub struct Recorder {
        pub files: RefCell<HashMap<String, String>>,
        pub ran: RefCell<Vec<String>>,
        /// stdout for commands, keyed by the joined argv.
        pub outputs: HashMap<String, String>,
        /// Commands that fail.
        pub fail: Vec<String>,
    }

    impl Host for Recorder {
        fn run(&self, argv: &[&str]) -> Option<CmdOut> {
            let key = argv.join(" ");
            Some(CmdOut {
                ok: !self.fail.contains(&key),
                stdout: self.outputs.get(&key).cloned().unwrap_or_default(),
                stderr: if self.fail.contains(&key) {
                    "boom".into()
                } else {
                    String::new()
                },
            })
        }
        fn run_change(&self, argv: &[&str]) -> Option<CmdOut> {
            self.ran.borrow_mut().push(argv.join(" "));
            self.run(argv)
        }
        fn write_file(&self, path: &str, content: &str) -> Result<(), String> {
            self.files
                .borrow_mut()
                .insert(path.to_string(), content.to_string());
            Ok(())
        }
        fn read(&self, path: &str) -> Option<String> {
            self.files.borrow().get(path).cloned()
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
}

#[cfg(test)]
mod tests {
    use super::testing::Recorder;
    use super::*;

    #[test]
    fn move_mount_lines() {
        let t = "#bp-unmounted UUID=a /srv/x xfs defaults 0 2\nUUID=b /srv/y xfs defaults 0 2\n";
        assert_eq!(
            move_mount_line(t, "/srv/x", "/srv/z"),
            "UUID=a /srv/z xfs defaults 0 2\nUUID=b /srv/y xfs defaults 0 2\n"
        );
        assert_eq!(
            move_mount_line(t, "/srv/y", "/data/y"),
            "#bp-unmounted UUID=a /srv/x xfs defaults 0 2\nUUID=b /data/y xfs defaults 0 2\n"
        );
        // Leftovers bp commented out for the same volume go; other comments and
        // other volumes stay.
        let messy = "# mine\n#bp-unmounted UUID=a /srv/old btrfs subvol=/@v 0 0\n\
            #bp-unmounted UUID=a /srv/x btrfs subvol=/@v 0 0\n\
            #bp-unmounted UUID=a /srv/w btrfs subvol=/@w 0 0\n";
        assert_eq!(
            move_mount_line(messy, "/srv/x", "/srv/old"),
            "# mine\nUUID=a /srv/old btrfs subvol=/@v 0 0\n#bp-unmounted UUID=a /srv/w btrfs subvol=/@w 0 0\n"
        );
    }

    #[test]
    fn comment_lines_round_trip() {
        let t = "UUID=a /srv/x xfs defaults 0 2\nUUID=b /srv/y xfs defaults 0 2\n";
        let off = comment_lines(t, "/srv/x", true);
        assert_eq!(
            off,
            "#bp-unmounted UUID=a /srv/x xfs defaults 0 2\nUUID=b /srv/y xfs defaults 0 2\n"
        );
        assert_eq!(comment_lines(&off, "/srv/x", false), t);
        assert_eq!(comment_lines(&off, "/srv/x", true), off);
    }

    #[test]
    fn file_steps() {
        let h = Recorder::default();
        h.files.borrow_mut().insert(
            "/etc/fstab".into(),
            "# UUID=x /a\nUUID=x /a btrfs defaults 0 0\nUUID=y /b xfs defaults 0 0".into(),
        );
        apply(
            &h,
            &Step::RemoveLines {
                path: "/etc/fstab".into(),
                field: "UUID=x".into(),
            },
        )
        .unwrap();
        let line = "UUID=z /c btrfs defaults 0 0";
        for _ in 0..2 {
            apply(
                &h,
                &Step::AppendLine {
                    path: "/etc/fstab".into(),
                    line: line.into(),
                },
            )
            .unwrap();
        }
        assert_eq!(
            h.files.borrow()["/etc/fstab"],
            "# UUID=x /a\nUUID=y /b xfs defaults 0 0\nUUID=z /c btrfs defaults 0 0\n"
        );
    }

    #[test]
    fn append_output_skips_known_lines() {
        let mut h = Recorder::default();
        h.outputs.insert(
            "mdadm --detail --brief /dev/md/data".into(),
            "ARRAY /dev/md/data metadata=1.2 UUID=1\n".into(),
        );
        let s = Step::AppendOutput {
            path: "/etc/mdadm/mdadm.conf".into(),
            argv: vec![
                "mdadm".into(),
                "--detail".into(),
                "--brief".into(),
                "/dev/md/data".into(),
            ],
        };
        apply(&h, &s).unwrap();
        apply(&h, &s).unwrap();
        assert_eq!(
            h.files.borrow()["/etc/mdadm/mdadm.conf"],
            "ARRAY /dev/md/data metadata=1.2 UUID=1\n"
        );
    }

    #[test]
    fn stops_at_first_failure() {
        let mut h = Recorder::default();
        h.fail.push("false".into());
        let mut p = Plan::new("test");
        p.run(&["true"]).run(&["false"]).run(&["never"]);
        let x = Exec {
            dry_run: false,
            yes: true,
            json: true,
            no_input: true,
        };
        let e = execute(&h, &p, &x).unwrap_err();
        assert!(e.contains("boom") && e.contains("1 step(s) before"));
        assert_eq!(*h.ran.borrow(), vec!["true", "false"]);
    }

    #[test]
    fn destructive_needs_yes_without_a_terminal() {
        let h = Recorder::default();
        let mut p = Plan::new("destroy zfs pool tank");
        p.destroys.push("pool tank and all its data".into());
        p.run(&["zpool", "destroy", "tank"]);
        let x = Exec {
            dry_run: false,
            yes: false,
            json: true,
            no_input: true,
        };
        assert!(execute(&h, &p, &x).unwrap_err().contains("--yes"));
        assert!(h.ran.borrow().is_empty());
    }

    #[test]
    fn quoting() {
        assert_eq!(
            Step::run(&["zfs", "set", "a=b c", "it's"]).describe(),
            "zfs set 'a=b c' 'it'\\''s'"
        );
    }
}
