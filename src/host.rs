//! Access to the machine: running tools and reading files.
//!
//! Everything that touches the system goes through [`Host`], so detection can be
//! tested against recorded output (see `tests/fixtures/`).

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::Command;

/// Result of running a tool.
#[derive(Debug, Clone)]
pub struct CmdOut {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

pub trait Host {
    /// Run a read-only command. `None` when the program isn't installed.
    fn run(&self, argv: &[&str]) -> Option<CmdOut>;
    /// Read a whole file (or sysfs/procfs entry). `None` if it can't be read.
    fn read(&self, path: &str) -> Option<String>;
    /// Names of the entries of a directory, sorted. Empty if it can't be read.
    fn list(&self, path: &str) -> Vec<String>;
    /// Target of a symlink, as stored.
    fn link(&self, path: &str) -> Option<String>;
    /// Run a read-only command that needs root (smartctl, vgs). The real host adds
    /// `sudo -n` when not root and allowed to.
    fn run_root(&self, argv: &[&str]) -> Option<CmdOut> {
        self.run(argv)
    }
    /// Run a command that changes the machine, as root (`sudo -n` when not root).
    fn run_change(&self, argv: &[&str]) -> Option<CmdOut> {
        self.run_root(argv)
    }
    /// Run a changing command as root on the terminal (stdin, stdout and stderr
    /// inherited), so it can ask for a passphrase. Whether it succeeded; `None` when
    /// the program isn't installed.
    fn run_tty(&self, argv: &[&str]) -> Option<bool> {
        self.run_change(argv).map(|o| o.ok)
    }
    /// Start a long-running command as root with its stderr piped (stdin and stdout
    /// closed), for following its progress. `None` when it can't run here.
    fn spawn_root(&self, _argv: &[&str]) -> Option<std::process::Child> {
        None
    }
    /// Replace a file's content, as root. Used for config files (fstab, mdadm.conf).
    fn write_file(&self, path: &str, _content: &str) -> Result<(), String> {
        Err(format!("can't write {path} here"))
    }
    /// Whether a program is installed.
    fn has(&self, prog: &str) -> bool;
    /// Modification time of a file, unix seconds.
    fn mtime(&self, path: &str) -> Option<i64>;
}

/// Find a program in PATH, then in the sbin directories that a normal user's PATH
/// often lacks (zpool, mdadm and vgs live there on Debian).
pub fn find_program(prog: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(
            ["/usr/local/sbin", "/usr/sbin", "/sbin"]
                .iter()
                .map(std::path::PathBuf::from),
        )
        .map(|d| d.join(prog))
        .find(|p| p.is_file())
}

/// The real machine.
pub struct SystemHost {
    pub verbose: bool,
    /// Prefix root-only reads with `sudo -n` when not running as root.
    pub sudo: bool,
}

impl SystemHost {
    pub fn new(verbose: bool, allow_sudo: bool) -> Self {
        SystemHost {
            verbose,
            sudo: allow_sudo && !is_root(),
        }
    }
}

fn is_root() -> bool {
    // Avoid a libc dependency: /proc/self/status has "Uid: real effective ...".
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|u| u == "0"))
        })
        .unwrap_or(false)
}

impl Host for SystemHost {
    fn run(&self, argv: &[&str]) -> Option<CmdOut> {
        if self.verbose {
            eprintln!("+ {}", argv.join(" "));
        }
        let prog = find_program(argv[0])?;
        let out = Command::new(prog)
            .args(&argv[1..])
            .env("LC_ALL", "C")
            .output();
        match out {
            Ok(o) => Some(CmdOut {
                ok: o.status.success(),
                stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(CmdOut {
                ok: false,
                stdout: String::new(),
                stderr: e.to_string(),
            }),
        }
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn list(&self, path: &str) -> Vec<String> {
        list_dir(Path::new(path))
    }

    fn link(&self, path: &str) -> Option<String> {
        std::fs::read_link(path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    }

    fn has(&self, prog: &str) -> bool {
        find_program(prog).is_some()
    }

    fn mtime(&self, path: &str) -> Option<i64> {
        let m = std::fs::metadata(path).ok()?.modified().ok()?;
        m.duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64)
    }

    fn write_file(&self, path: &str, content: &str) -> Result<(), String> {
        if self.verbose {
            eprintln!("+ write {path}");
        }
        if !self.sudo {
            return write_atomic(Path::new(path), content).map_err(|e| format!("{path}: {e}"));
        }
        // Not root: `sudo -n tee` with the content on stdin.
        use std::io::Write;
        use std::process::Stdio;
        let tee = find_program("tee").ok_or("tee not found")?;
        let mut child = Command::new("sudo")
            .args(["-n".as_ref(), tee.as_os_str(), path.as_ref()])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("sudo: {e}"))?;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(content.as_bytes())
            .map_err(|e| e.to_string())?;
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "writing {path}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn run_tty(&self, argv: &[&str]) -> Option<bool> {
        let prog = find_program(argv[0])?;
        if self.verbose {
            eprintln!("+ {}", argv.join(" "));
        }
        let mut cmd = if self.sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&prog);
            c
        } else {
            Command::new(&prog)
        };
        Some(
            cmd.args(&argv[1..])
                .env("LC_ALL", "C")
                .status()
                .map(|s| s.success())
                .unwrap_or(false),
        )
    }

    fn spawn_root(&self, argv: &[&str]) -> Option<std::process::Child> {
        use std::process::Stdio;
        let prog = find_program(argv[0])?;
        if self.verbose {
            eprintln!("+ {}", argv.join(" "));
        }
        let mut cmd = if self.sudo {
            let mut c = Command::new("sudo");
            c.arg("-n").arg(&prog);
            c
        } else {
            Command::new(&prog)
        };
        cmd.args(&argv[1..])
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()
    }

    fn run_root(&self, argv: &[&str]) -> Option<CmdOut> {
        if self.sudo {
            // Only use sudo if the tool exists, so "not installed" stays distinguishable.
            let prog = find_program(argv[0])?;
            let prog = prog.to_string_lossy();
            let mut v = vec!["sudo", "-n", prog.as_ref()];
            v.extend_from_slice(&argv[1..]);
            self.run(&v)
        } else {
            self.run(argv)
        }
    }
}

/// Write next to the file and rename over it, keeping the old file's permissions.
fn write_atomic(p: &Path, content: &str) -> std::io::Result<()> {
    let tmp = p.with_extension("bp-new");
    std::fs::write(&tmp, content)?;
    if let Ok(m) = std::fs::metadata(p) {
        std::fs::set_permissions(&tmp, m.permissions())?;
    }
    std::fs::rename(&tmp, p)
}

fn list_dir(p: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(p)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// A recorded machine, for tests.
#[cfg(test)]
///
/// Layout of a fixture directory:
/// - `fs/...` mirrors the paths that are read (`fs/proc/mounts`, `fs/sys/block/...`).
///   Symlinks are stored as files named `<name>@` holding the target.
/// - `cmd/<argv joined with spaces, '/' replaced by '%'>` holds a command's stdout.
///   A missing file means the program is not installed.
pub struct FixtureHost {
    pub root: PathBuf,
}

#[cfg(test)]
impl FixtureHost {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        FixtureHost { root: root.into() }
    }
    fn fs(&self, path: &str) -> PathBuf {
        self.root.join("fs").join(path.trim_start_matches('/'))
    }
}

#[cfg(test)]
impl Host for FixtureHost {
    fn run(&self, argv: &[&str]) -> Option<CmdOut> {
        let key = argv.join(" ").replace('/', "%");
        let p = self.root.join("cmd").join(&key);
        std::fs::read_to_string(p).ok().map(|stdout| CmdOut {
            ok: true,
            stdout,
            stderr: String::new(),
        })
    }
    fn has(&self, prog: &str) -> bool {
        list_dir(&self.root.join("cmd"))
            .iter()
            .any(|n| n == prog || n.starts_with(&format!("{prog} ")))
    }
    fn mtime(&self, path: &str) -> Option<i64> {
        let p = format!("{}@mtime", self.fs(path).display());
        std::fs::read_to_string(p).ok()?.trim().parse().ok()
    }
    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.fs(path)).ok()
    }
    fn list(&self, path: &str) -> Vec<String> {
        let mut v: Vec<String> = list_dir(&self.fs(path))
            .into_iter()
            .map(|n| n.trim_end_matches('@').to_string())
            .collect();
        v.dedup();
        v
    }
    fn link(&self, path: &str) -> Option<String> {
        let p = self.fs(path);
        let at = PathBuf::from(format!("{}@", p.display()));
        std::fs::read_to_string(at)
            .ok()
            .map(|s| s.trim().to_string())
    }
}
