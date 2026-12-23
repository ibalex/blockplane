//! `bp luks`: LUKS2 encryption with cryptsetup. bp adds disk safety, a UUID chosen up
//! front (so the crypttab line is in the plan), crypttab upkeep, and refusals that keep
//! you from locking yourself out (removing the last key, closing a volume in use).
//!
//! Passphrases are never seen by bp: when there is no key file, cryptsetup asks on the
//! terminal itself.

use clap::{Args, Subcommand};
use serde_json::json;

use super::{Ctx, print_json};
use crate::ask::{self, Fill, Item};
use crate::model::JSON_VERSION;
use crate::plan::{Plan, Step};
use crate::safety::{self, Machine};

const CRYPTTAB: &str = "/etc/crypttab";
/// bp's key store: `NAME.key` (plain, unlocks at boot) and `NAME.key.enc` (behind a
/// passphrase, unlocked with `bp luks open`). Root only.
pub const KEYS_DIR: &str = "/etc/blockplane/keys";
/// Where a passphrase-protected key is decrypted for the length of one bp run
/// (tmpfs, root only).
const RUN_DIR: &str = "/run/blockplane";
/// How key files are protected by a passphrase.
const OPENSSL: &[&str] = &[
    "openssl",
    "enc",
    "-aes-256-cbc",
    "-pbkdf2",
    "-iter",
    "600000",
];

#[derive(Subcommand)]
pub enum LuksCmd {
    /// Encrypt a disk, partition, md array or LV, open it, and add it to /etc/crypttab
    #[command(after_help = "Examples:
  bp luks format sdf                     passphrase only; unlock later with bp luks open
  bp luks key create media               then: bp luks format sdf --key media
                                         (unlocks at boot; a backup passphrase is asked)
  bp luks key create vault --passphrase  then: bp luks format sdg --key vault
                                         (boot never waits; bp luks open asks once)
  bp luks format md0 --name data_crypt
Then use /dev/mapper/NAME like a disk: bp btrfs create /dev/mapper/sdf_crypt -L data")]
    Format(Format),
    /// Unlock: by crypttab name, mapper name or device
    Open {
        /// Crypttab name or device (left out: picked from the locked ones)
        target: Option<String>,
        /// Mapper name for a device that isn't in crypttab (default DEVICE_crypt)
        #[arg(long)]
        name: Option<String>,
        /// Key file (default: the one in crypttab, else a passphrase is asked)
        #[arg(long)]
        key_file: Option<String>,
        /// Every locked volume in crypttab (each passphrase-protected key asked once)
        #[arg(short, long, conflicts_with_all = ["target", "name", "key_file"])]
        all: bool,
    },
    /// Lock again (refused while something on it is mounted or in use)
    Close {
        /// Mapper name (left out: picked from the open ones)
        name: Option<String>,
    },
    /// Every LUKS volume: device, open or locked, crypttab, key slots, cipher
    Ls,
    /// Close it, erase its key slots and header and forget it in crypttab: the data
    /// can't be read again (unless you have a header backup)
    Destroy {
        /// Crypttab name, mapper name or device (left out: picked)
        target: Option<String>,
        /// Also destroy what is on it (a filesystem, an LVM PV; needed without a
        /// terminal)
        #[arg(short, long)]
        recursive: bool,
    },
    /// Key slots: add, remove, change
    #[command(subcommand)]
    Key(KeyCmd),
    /// Header backups
    #[command(subcommand)]
    Header(HeaderCmd),
}

#[derive(Args)]
pub struct Format {
    /// Disk, partition, md array or LV (left out: picked from the free ones)
    pub target: Option<String>,
    /// Mapper name, /dev/mapper/NAME (default: DEVICE_crypt)
    #[arg(long)]
    pub name: Option<String>,
    /// A key from bp's store (`bp luks key create NAME`). A plain key unlocks at
    /// boot; a passphrase-protected one waits for `bp luks open`
    #[arg(short, long, conflicts_with = "key_file")]
    pub key: Option<String>,
    /// Any key file to format with (unlocks at boot, like a plain stored key)
    #[arg(long)]
    pub key_file: Option<String>,
    /// With a key: don't add the drive's own passphrase as a backup key slot
    #[arg(long)]
    pub no_passphrase: bool,
    /// Don't open it after formatting
    #[arg(long)]
    pub no_open: bool,
    /// Don't add it to /etc/crypttab
    #[arg(long)]
    pub no_crypttab: bool,
    /// Wipe old signatures on the device (never touches a device in use)
    #[arg(long)]
    pub force: bool,
}

#[derive(Subcommand)]
pub enum KeyCmd {
    /// Make a key in bp's store (/etc/blockplane/keys), to format drives with --key
    Create {
        /// Key name (letters, digits, _ - .)
        name: Option<String>,
        /// Protect the key with a passphrase: drives using it don't unlock at boot
        /// (and never hold it up); `bp luks open` asks the passphrase once for all
        #[arg(short, long)]
        passphrase: bool,
    },
    /// Keys in bp's store and the volumes that use them
    Ls,
    /// Add a passphrase or key file
    Add {
        target: Option<String>,
        /// The new key file (left out: a new passphrase is asked)
        #[arg(long)]
        key_file: Option<String>,
        /// An existing key file that unlocks it (default: crypttab's, else asked)
        #[arg(long)]
        unlock_key_file: Option<String>,
    },
    /// Remove a passphrase or key file (refused for the last one)
    Remove {
        target: Option<String>,
        /// The key file to remove (left out: the passphrase to remove is asked)
        #[arg(long)]
        key_file: Option<String>,
    },
    /// Replace a passphrase or key file with a new one
    Change {
        target: Option<String>,
        /// The current key file (left out: asked)
        #[arg(long)]
        key_file: Option<String>,
        /// The new key file (left out: a new passphrase is asked)
        #[arg(long)]
        new_key_file: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum HeaderCmd {
    /// Save the LUKS header to a file. Keep it off this machine: with it and a
    /// passphrase that was valid at the time, the data can be opened
    Backup {
        target: Option<String>,
        /// File to write (must not exist)
        #[arg(short, long)]
        output: Option<String>,
    },
}

/// A crypttab line.
#[derive(Debug, Clone, PartialEq)]
pub struct TabEntry {
    pub name: String,
    pub device: String,
    pub key: Option<String>,
    pub options: String,
}

pub fn parse_crypttab(text: &str) -> Vec<TabEntry> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            Some(TabEntry {
                name: f.first()?.to_string(),
                device: f.get(1)?.to_string(),
                key: f
                    .get(2)
                    .filter(|k| !matches!(**k, "none" | "-" | ""))
                    .map(|k| k.to_string()),
                options: f.get(3).map(|o| o.to_string()).unwrap_or_default(),
            })
        })
        .collect()
}

/// One LUKS volume as bp sees it.
#[derive(Debug, Clone)]
struct Luks {
    /// Kernel name of the encrypted device (`sdf`, `md0`).
    kname: String,
    uuid: Option<String>,
    /// Mapper name while it's open.
    open: Option<String>,
    /// Kernel name of the open mapping (`dm-3`).
    open_kname: Option<String>,
    tab: Option<TabEntry>,
}

impl Luks {
    /// The name people use: the open mapping, else crypttab's, else the device.
    fn name(&self) -> String {
        self.open
            .clone()
            .or_else(|| self.tab.as_ref().map(|t| t.name.clone()))
            .unwrap_or_else(|| self.kname.clone())
    }
}

/// `TYPE` and `UUID` of a device: lsblk, else asking blkid to read the device itself
/// (lsblk has neither without udev).
fn probe(c: &Ctx, m: &Machine, kname: &str) -> (Option<String>, Option<String>) {
    let d = &m.block.devs[kname];
    if d.fstype.is_some() {
        return (d.fstype.clone(), d.uuid.clone());
    }
    let out = c
        .host
        .run_root(&["blkid", "-p", "-o", "export", &format!("/dev/{kname}")])
        .filter(|o| o.ok)
        .map(|o| o.stdout)
        .unwrap_or_default();
    let get = |k: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
            .map(String::from)
    };
    (get("TYPE"), get("UUID"))
}

/// Every LUKS volume on the machine.
fn volumes(c: &Ctx, m: &Machine) -> Vec<Luks> {
    let tab = parse_crypttab(&c.host.read(CRYPTTAB).unwrap_or_default());
    let mut out = vec![];
    for (k, d) in &m.block.devs {
        if !matches!(d.typ.as_str(), "disk" | "part" | "lvm" | "loop") && !d.typ.starts_with("raid")
        {
            continue;
        }
        let (fstype, uuid) = probe(c, m, k);
        if fstype.as_deref() != Some("crypto_LUKS") {
            continue;
        }
        let child = d
            .children
            .iter()
            .find(|ch| m.block.devs.get(*ch).is_some_and(|x| x.typ == "crypt"));
        let tab = tab
            .iter()
            .find(|t| tab_matches(c, m, t, k, uuid.as_deref()))
            .cloned();
        out.push(Luks {
            kname: k.clone(),
            uuid,
            open: child.map(|ch| m.block.devs[ch].name.clone()),
            open_kname: child.cloned(),
            tab,
        });
    }
    out
}

/// Whether a crypttab device field (`UUID=...`, `/dev/...`, by-id) is this device.
fn tab_matches(c: &Ctx, m: &Machine, t: &TabEntry, kname: &str, uuid: Option<&str>) -> bool {
    match t.device.strip_prefix("UUID=") {
        Some(u) => uuid == Some(u),
        None => m.block.resolve(c.host, &t.device).as_deref() == Some(kname),
    }
}

/// A LUKS volume by crypttab name, mapper name or device.
fn find(c: &Ctx, m: &Machine, arg: &str) -> Result<Luks, String> {
    let vols = volumes(c, m);
    let arg_n = arg.trim_start_matches("/dev/mapper/");
    if let Some(v) = vols.iter().find(|v| {
        v.open.as_deref() == Some(arg_n) || v.tab.as_ref().is_some_and(|t| t.name == arg_n)
    }) {
        return Ok(v.clone());
    }
    let d = safety::resolve(m, c.host, arg)?;
    vols.into_iter()
        .find(|v| v.kname == d.kname)
        .ok_or_else(|| format!("{} is not a LUKS volume; see `bp luks ls`", d.kname))
}

fn items(vols: &[Luks]) -> Vec<Item> {
    ask::rows(
        vols.iter()
            .map(|v| {
                vec![
                    v.name(),
                    v.kname.clone(),
                    if v.open.is_some() { "open" } else { "locked" }.into(),
                ]
            })
            .collect(),
    )
}

fn pick(
    f: &mut Fill,
    c: &Ctx,
    m: &Machine,
    given: &Option<String>,
    keep: impl Fn(&Luks) -> bool,
    title: &str,
) -> Result<Luks, String> {
    let name = match given {
        Some(g) => g.clone(),
        None => {
            let vols: Vec<Luks> = volumes(c, m).into_iter().filter(|v| keep(v)).collect();
            f.pick(given, "LUKS volume", title, items(&vols), None)?
        }
    };
    find(c, m, &name)
}

fn valid_name(n: &str) -> Result<(), String> {
    if !n.is_empty()
        && n.len() <= 64
        && n.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "_-.".contains(ch))
    {
        Ok(())
    } else {
        Err(format!(
            "mapper name may use letters, digits, _ - . only: {n}"
        ))
    }
}

/// A passphrase can only be typed on a terminal.
fn need_terminal(c: &Ctx, what: &str) -> Result<(), String> {
    if ask::can_ask(c) {
        Ok(())
    } else {
        Err(format!(
            "{what} needs a key file here (--key-file), or a terminal to type the passphrase"
        ))
    }
}

/// `cryptsetup luksDump --dump-json-metadata`: (active key slots, cipher).
fn dump(c: &Ctx, kname: &str) -> (Option<usize>, Option<String>) {
    let Ok(out) = c.read(&[
        "cryptsetup",
        "luksDump",
        "--dump-json-metadata",
        &format!("/dev/{kname}"),
    ]) else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&out) else {
        return (None, None);
    };
    let slots = v["keyslots"].as_object().map(|o| o.len());
    let cipher = v["segments"]
        .as_object()
        .and_then(|o| o.values().next())
        .and_then(|s| s["encryption"].as_str())
        .map(String::from);
    (slots, cipher)
}

pub fn run(c: &Ctx, cmd: &LuksCmd) -> Result<u8, String> {
    c.require("cryptsetup")?;
    let m = c.machine();
    match cmd {
        LuksCmd::Format(a) => {
            let mut f = Fill::new(c);
            let target = f.pick(
                &a.target,
                "device",
                "devices to encrypt",
                // Not a LUKS volume again inside an open one.
                ask::new_devices(&m)
                    .into_iter()
                    .filter(|i| !i.value.starts_with("/dev/mapper/"))
                    .collect(),
                None,
            )?;
            f.done();
            let p = plan_format(c, &m, a, &target)?;
            c.execute(&p)
        }
        LuksCmd::Open { all: true, .. } => {
            let locked: Vec<Luks> = volumes(c, &m)
                .into_iter()
                .filter(|v| v.open.is_none() && v.tab.is_some())
                .collect();
            if locked.is_empty() {
                return c.execute(&Plan::unchanged("open every locked volume in crypttab"));
            }
            need_terminal(c, "luks open --all")?;
            let mut p = Plan::new(format!("open {} locked volume(s)", locked.len()));
            let mut keys: Vec<Key> = vec![];
            let mut names = vec![];
            for v in &locked {
                let t = v.tab.as_ref().expect("filtered");
                let key = t.key.clone().map(Key::of);
                let usable = key.as_ref().map(|k| k.unlock(&mut p));
                let dev = safety::stable_path(&m, c.host, &v.kname);
                open_step(&mut p, &dev, &t.name, usable.as_deref());
                names.push(t.name.clone());
                if let Some(k) = key.filter(|k| !keys.contains(k)) {
                    keys.push(k);
                }
            }
            for k in &keys {
                k.forget(&mut p);
            }
            let code = c.execute(&p)?;
            if !c.exec.dry_run {
                mount_opened(c, &names);
            }
            Ok(code)
        }
        LuksCmd::Open {
            target,
            name,
            key_file,
            ..
        } => {
            let mut f = Fill::new(c);
            let v = pick(
                &mut f,
                c,
                &m,
                target,
                |v| v.open.is_none(),
                "locked LUKS volumes",
            )?;
            f.done();
            let p = plan_open(c, &m, &v, name.as_deref(), key_file.as_deref())?;
            let code = c.execute(&p)?;
            if p.changed && !c.exec.dry_run {
                let n = name
                    .clone()
                    .or_else(|| v.tab.as_ref().map(|t| t.name.clone()))
                    .unwrap_or_else(|| format!("{}_crypt", v.kname));
                mount_opened(c, &[n]);
            }
            Ok(code)
        }
        LuksCmd::Close { name } => {
            let mut f = Fill::new(c);
            let v = pick(
                &mut f,
                c,
                &m,
                name,
                |v| v.open.is_some(),
                "open LUKS volumes",
            )?;
            f.done();
            let Some(mapper) = &v.open else {
                return c.execute(&Plan::unchanged(format!(
                    "close {} (already locked)",
                    v.name()
                )));
            };
            refuse_in_use(&m, &v)?;
            let mut p = Plan::new(format!("close {mapper} (lock {})", v.kname));
            p.run(&["cryptsetup", "close", mapper]);
            c.execute(&p)
        }
        LuksCmd::Ls => {
            let vols = volumes(c, &m);
            let rows: Vec<(Luks, Option<usize>, Option<String>)> = vols
                .into_iter()
                .map(|v| {
                    let (s, ci) = dump(c, &v.kname);
                    (v, s, ci)
                })
                .collect();
            if c.json() {
                let j: Vec<_> = rows
                    .iter()
                    .map(|(v, s, ci)| {
                        json!({"name": v.name(), "device": v.kname, "uuid": v.uuid,
                               "open": v.open, "crypttab": v.tab.as_ref().map(|t| &t.name),
                               "key_file": v.tab.as_ref().and_then(|t| t.key.clone()),
                               "key_slots": s, "cipher": ci})
                    })
                    .collect();
                print_json(json!({"version": JSON_VERSION, "luks": j}));
            } else if rows.is_empty() {
                println!("    no LUKS volumes");
            } else {
                let mut t = vec![
                    [
                        "NAME", "DEVICE", "STATE", "CRYPTTAB", "KEY", "SLOTS", "CIPHER",
                    ]
                    .map(String::from)
                    .to_vec(),
                ];
                for (v, s, ci) in &rows {
                    t.push(vec![
                        v.name(),
                        v.kname.clone(),
                        if v.open.is_some() { "open" } else { "locked" }.into(),
                        v.tab
                            .as_ref()
                            .map(|t| t.name.clone())
                            .unwrap_or_else(|| "-".into()),
                        match &v.tab {
                            Some(TabEntry { key: Some(k), .. }) => k.clone(),
                            Some(_) => "passphrase".into(),
                            None => "-".into(),
                        },
                        s.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                        ci.clone().unwrap_or_else(|| "-".into()),
                    ]);
                }
                print!("{}", crate::render::indent(&crate::render::table(&t)));
            }
            Ok(0)
        }
        LuksCmd::Destroy { target, recursive } => {
            let mut f = Fill::new(c);
            let v = pick(&mut f, c, &m, target, |_| true, "LUKS volumes")?;
            f.done();
            c.execute(&plan_destroy(c, &m, &v, *recursive)?)
        }
        LuksCmd::Key(KeyCmd::Create { name, passphrase }) => {
            let mut f = Fill::new(c);
            let name = f.text(name, "key name", "Key name", None, None)?;
            f.done();
            c.execute(&plan_key_create(c, &name, *passphrase)?)
        }
        LuksCmd::Key(KeyCmd::Ls) => {
            let tab = parse_crypttab(&c.host.read(CRYPTTAB).unwrap_or_default());
            let keys = stored_keys(c);
            let users = |path: &str| -> Vec<String> {
                tab.iter()
                    .filter(|t| t.key.as_deref() == Some(path))
                    .map(|t| t.name.clone())
                    .collect()
            };
            if c.json() {
                let j: Vec<_> = keys
                    .iter()
                    .map(|(n, p, l)| {
                        json!({"name": n, "path": p, "passphrase": l,
                        "unlocks_at_boot": !l, "used_by": users(p)})
                    })
                    .collect();
                print_json(json!({"version": JSON_VERSION, "keys": j}));
            } else if keys.is_empty() {
                println!("    no keys in {KEYS_DIR} (bp luks key create NAME)");
            } else {
                let mut t = vec![
                    ["NAME", "PROTECTED", "AT BOOT", "USED BY", "FILE"]
                        .map(String::from)
                        .to_vec(),
                ];
                for (n, p, l) in &keys {
                    let u = users(p);
                    t.push(vec![
                        n.clone(),
                        if *l { "passphrase" } else { "no" }.into(),
                        if *l {
                            "waits for bp luks open"
                        } else {
                            "unlocks"
                        }
                        .into(),
                        if u.is_empty() {
                            "-".into()
                        } else {
                            u.join(", ")
                        },
                        p.clone(),
                    ]);
                }
                print!("{}", crate::render::indent(&crate::render::table(&t)));
            }
            Ok(0)
        }
        LuksCmd::Key(k) => {
            let mut f = Fill::new(c);
            let t = match k {
                KeyCmd::Add { target, .. }
                | KeyCmd::Remove { target, .. }
                | KeyCmd::Change { target, .. } => target,
                KeyCmd::Create { .. } | KeyCmd::Ls => unreachable!(),
            };
            let v = pick(&mut f, c, &m, t, |_| true, "LUKS volumes")?;
            f.done();
            c.execute(&plan_key(c, &v, k)?)
        }
        LuksCmd::Header(HeaderCmd::Backup { target, output }) => {
            let mut f = Fill::new(c);
            let v = pick(&mut f, c, &m, target, |_| true, "LUKS volumes")?;
            let def = format!("/root/luks-header-{}.img", v.name());
            let out = f.text(
                output,
                "output file",
                "Write the header to",
                Some(&def),
                Some("-o"),
            )?;
            f.done();
            if c.host.mtime(&out).is_some() || c.host.read(&out).is_some() {
                return Err(format!("{out} exists already; pick another file"));
            }
            let mut p = Plan::new(format!("back up the LUKS header of {}", v.name()));
            p.run(&[
                "cryptsetup",
                "luksHeaderBackup",
                &format!("/dev/{}", v.kname),
                "--header-backup-file",
                &out,
            ]);
            p.run(&["chmod", "600", &out]);
            p.warn("keep it off this machine; it opens the data with any passphrase valid today, even after you remove that passphrase");
            c.execute(&p)
        }
    }
}

fn refuse_in_use(m: &Machine, v: &Luks) -> Result<(), String> {
    if let Some(k) = &v.open_kname {
        let uses = safety::active_uses(m, k);
        if !uses.is_empty() {
            return Err(format!(
                "{} is in use: {}; stop using it first",
                v.name(),
                uses.join(", ")
            ));
        }
    }
    Ok(())
}

fn plan_format(c: &Ctx, m: &Machine, a: &Format, target: &str) -> Result<Plan, String> {
    let checked = safety::check_new(m, c.host, &[target.to_string()], a.force)?;
    let d = &checked.devices[0];
    let name = a
        .name
        .clone()
        .unwrap_or_else(|| format!("{}_crypt", d.kname));
    valid_name(&name)?;
    let tab = parse_crypttab(&c.host.read(CRYPTTAB).unwrap_or_default());
    if !a.no_crypttab && tab.iter().any(|t| t.name == name) {
        return Err(format!(
            "{CRYPTTAB} already has a volume named {name}; pick another --name"
        ));
    }
    if m.block
        .devs
        .values()
        .any(|x| x.typ == "crypt" && x.name == name)
    {
        return Err(format!(
            "/dev/mapper/{name} is already open; pick another --name"
        ));
    }
    let key = match (&a.key, &a.key_file) {
        (Some(n), _) => Some(stored_key(c, n)?),
        (_, Some(k)) => {
            if c.host.mtime(k).is_none() && !root_exists(c, k) {
                return Err(format!("no key file {k}"));
            }
            Some(Key::Plain(k.clone()))
        }
        _ => None,
    };
    let tty = ask::can_ask(c);
    match &key {
        None => need_terminal(c, "luks format")?,
        Some(Key::Locked(_)) if !tty => {
            return Err(
                "a passphrase-protected key needs a terminal to type its passphrase".into(),
            );
        }
        _ => {}
    }
    let uuid = super::new_uuid(c.host)?;
    let mut p = Plan::new(format!("encrypt {} as LUKS2 ({name})", d.kname));
    p.warnings = checked.warnings.clone();
    for w in &checked.wipe {
        p.run(&["wipefs", "-a", w]);
    }
    let mut fmt = vec![
        "cryptsetup",
        "luksFormat",
        "-q",
        "--type",
        "luks2",
        "--uuid",
        &uuid,
    ];
    // The key cryptsetup reads: a plain file, or the decrypted copy in /run.
    let usable = key.as_ref().map(|k| k.unlock(&mut p));
    match &usable {
        Some(k) => {
            fmt.extend(["--key-file", k, &d.path]);
            p.run(&fmt);
            // The drive's own passphrase as a backup key slot.
            if a.no_passphrase {
                p.warn("--no-passphrase: the key is the only way in; keep a copy of it off this machine");
            } else if tty {
                p.push(Step::Prompt {
                    argv: ["cryptsetup", "luksAddKey", "-y", "--key-file", k, &d.path]
                        .map(String::from)
                        .to_vec(),
                });
            } else {
                p.warn(format!(
                    "no terminal, so no backup passphrase; add one later: bp luks key add {name}"
                ));
            }
        }
        None => {
            fmt.extend(["--verify-passphrase", &d.path]);
            p.push(Step::Prompt {
                argv: fmt.iter().map(|s| s.to_string()).collect(),
            });
        }
    }
    if !a.no_open {
        open_step(&mut p, &d.path, &name, usable.as_deref());
    }
    if let Some(k) = &key {
        k.forget(&mut p);
    }
    if !a.no_crypttab {
        p.push(Step::AppendLine {
            path: CRYPTTAB.into(),
            line: tab_line(&name, &uuid, key.as_ref()),
        });
        match &key {
            Some(Key::Plain(_)) => {}
            Some(Key::Locked(_)) => {
                p.warn(format!(
                    "not unlocked at boot (noauto): run bp luks open {name}, or bp luks open --all"
                ));
            }
            None => {
                p.warn(format!(
                    "passphrase only: not unlocked at boot (noauto), so boot never waits; run bp luks open {name}"
                ));
            }
        }
    }
    p.warn(format!(
        "back up the header next: bp luks header backup {name} -o FILE"
    ));
    p.destroys.push(format!("everything on {}", d.kname));
    p.confirm_word = Some(d.kname.clone());
    Ok(p)
}

/// A key that opens a volume.
#[derive(Debug, Clone, PartialEq)]
enum Key {
    /// A key file cryptsetup can read as it is.
    Plain(String),
    /// A key file behind a passphrase (`*.key.enc`).
    Locked(String),
}

impl Key {
    fn of(path: String) -> Key {
        if path.ends_with(".enc") {
            Key::Locked(path)
        } else {
            Key::Plain(path)
        }
    }

    /// The decrypted copy of a locked key, in /run for this run only.
    fn tmp(enc: &str) -> String {
        let base = enc.rsplit('/').next().unwrap_or(enc);
        format!("{RUN_DIR}/{}", base.trim_end_matches(".enc"))
    }

    /// Steps that make the key readable; returns the path to give cryptsetup.
    fn unlock(&self, p: &mut Plan) -> String {
        match self {
            Key::Plain(k) => k.clone(),
            Key::Locked(e) => {
                let t = Key::tmp(e);
                if !p
                    .steps
                    .iter()
                    .any(|s| s.describe().contains(&format!("-out {t}")))
                {
                    p.run(&["install", "-d", "-m", "700", RUN_DIR]);
                    let mut argv: Vec<String> = OPENSSL.iter().map(|x| x.to_string()).collect();
                    argv.extend(["-d", "-in", e, "-out", &t].map(String::from));
                    p.push(Step::Prompt { argv });
                }
                t
            }
        }
    }

    /// Remove the decrypted copy again.
    fn forget(&self, p: &mut Plan) {
        if let Key::Locked(e) = self {
            p.run(&["shred", "-u", &Key::tmp(e)]);
        }
    }
}

/// The crypttab line: a plain key unlocks at boot; a passphrase or a locked key
/// waits for `bp luks open` (noauto), so boot never stops to ask.
fn tab_line(name: &str, uuid: &str, key: Option<&Key>) -> String {
    match key {
        Some(Key::Plain(k)) => format!("{name} UUID={uuid} {k} luks,nofail"),
        Some(Key::Locked(e)) => format!("{name} UUID={uuid} {e} luks,noauto,nofail"),
        None => format!("{name} UUID={uuid} none luks,noauto,nofail"),
    }
}

fn root_exists(c: &Ctx, path: &str) -> bool {
    c.host.run_root(&["test", "-e", path]).is_some_and(|o| o.ok)
}

/// A key from bp's store by name.
fn stored_key(c: &Ctx, name: &str) -> Result<Key, String> {
    valid_name(name)?;
    let plain = format!("{KEYS_DIR}/{name}.key");
    let locked = format!("{plain}.enc");
    if root_exists(c, &plain) {
        Ok(Key::Plain(plain))
    } else if root_exists(c, &locked) {
        Ok(Key::Locked(locked))
    } else {
        Err(format!(
            "no key {name} in {KEYS_DIR}; make it with bp luks key create {name}"
        ))
    }
}

/// Stored keys: (name, path, protected by a passphrase).
pub(crate) fn stored_keys(c: &Ctx) -> Vec<(String, String, bool)> {
    let out = c
        .host
        .run_root(&["ls", "-1", KEYS_DIR])
        .filter(|o| o.ok)
        .map(|o| o.stdout)
        .unwrap_or_default();
    let mut v: Vec<(String, String, bool)> = out
        .lines()
        .filter_map(|f| {
            let (n, locked) = match f.strip_suffix(".key.enc") {
                Some(n) => (n, true),
                None => (f.strip_suffix(".key")?, false),
            };
            Some((n.to_string(), format!("{KEYS_DIR}/{f}"), locked))
        })
        .collect();
    v.sort();
    v
}

fn plan_key_create(c: &Ctx, name: &str, passphrase: bool) -> Result<Plan, String> {
    valid_name(name)?;
    if let Some((_, path, _)) = stored_keys(c).into_iter().find(|(n, _, _)| n == name) {
        return Err(format!("key {name} already exists ({path})"));
    }
    if passphrase && !ask::can_ask(c) {
        return Err("--passphrase needs a terminal to type the passphrase".into());
    }
    let plain = format!("{KEYS_DIR}/{name}.key");
    let mut p = Plan::new(format!(
        "create key {name}{}",
        if passphrase {
            " (protected by a passphrase)"
        } else {
            ""
        }
    ));
    p.run(&["install", "-d", "-m", "700", KEYS_DIR]);
    if passphrase {
        let enc = format!("{plain}.enc");
        let tmp = Key::tmp(&enc);
        p.run(&["install", "-d", "-m", "700", RUN_DIR]);
        p.run(&["openssl", "rand", "-out", &tmp, "64"]);
        let mut argv: Vec<String> = OPENSSL.iter().map(|x| x.to_string()).collect();
        argv.extend(["-e", "-salt", "-in", &tmp, "-out", &enc].map(String::from));
        p.push(Step::Prompt { argv });
        p.run(&["shred", "-u", &tmp]);
        p.run(&["chmod", "400", &enc]);
        p.notes.push(format!(
            "drives formatted with --key {name} don't unlock at boot; bp luks open --all asks this passphrase once"
        ));
    } else {
        p.run(&[
            "dd",
            "if=/dev/urandom",
            &format!("of={plain}"),
            "bs=64",
            "count=1",
            "status=none",
        ]);
        p.run(&["chmod", "400", &plain]);
        p.notes.push(format!(
            "drives formatted with --key {name} unlock at boot; keep a copy of {plain} off this machine"
        ));
    }
    Ok(p)
}

/// After `bp luks open`: mount the fstab entries that sit on the opened volumes
/// (they are `noauto` when the volume doesn't unlock at boot).
fn mount_opened(c: &Ctx, names: &[String]) {
    let fstab = c.host.read("/etc/fstab").unwrap_or_default();
    for n in names {
        let Some(uuid) = c
            .host
            .run_root(&[
                "blkid",
                "-s",
                "UUID",
                "-o",
                "value",
                &format!("/dev/mapper/{n}"),
            ])
            .filter(|o| o.ok)
            .map(|o| o.stdout.trim().to_string())
            .filter(|u| !u.is_empty())
        else {
            continue;
        };
        let mut targets: Vec<&str> = fstab
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() >= 2 && f[0] == format!("UUID={uuid}")).then_some(f[1])
            })
            .collect();
        targets.sort_by_key(|t| t.len());
        for t in targets {
            println!("$ mount {t}");
            match c.host.run_change(&["mount", t]) {
                Some(o) if o.ok => {}
                Some(o) => eprintln!(
                    "bp: mount {t}: {}",
                    super::first_error(&o.stderr, &o.stdout)
                ),
                None => eprintln!("bp: mount is not installed"),
            }
        }
    }
}

/// Whether a device is a LUKS volume that doesn't unlock at boot (crypttab
/// `noauto`): what's on it must not hold up boot either.
pub fn unlocks_late(c: &Ctx, m: &Machine, dev: &str) -> bool {
    let k = dev.trim_start_matches("/dev/");
    let Some(d) = m
        .block
        .devs
        .values()
        .find(|d| d.kname == k || format!("mapper/{}", d.name) == k || d.name == k)
    else {
        return false;
    };
    if d.typ != "crypt" {
        return false;
    }
    parse_crypttab(&c.host.read(CRYPTTAB).unwrap_or_default())
        .iter()
        .any(|t| t.name == d.name && t.options.split(',').any(|o| o == "noauto"))
}

fn open_step(p: &mut Plan, dev: &str, name: &str, key: Option<&str>) {
    match key {
        Some(k) => {
            p.run(&["cryptsetup", "open", "--key-file", k, dev, name]);
        }
        None => {
            p.push(Step::Prompt {
                argv: ["cryptsetup", "open", dev, name].map(String::from).to_vec(),
            });
        }
    }
}

fn plan_open(
    c: &Ctx,
    m: &Machine,
    v: &Luks,
    name: Option<&str>,
    key: Option<&str>,
) -> Result<Plan, String> {
    if let Some(o) = &v.open {
        return Ok(Plan::unchanged(format!("open {o} (already open)")));
    }
    let name = name
        .map(String::from)
        .or_else(|| v.tab.as_ref().map(|t| t.name.clone()))
        .unwrap_or_else(|| format!("{}_crypt", v.kname));
    valid_name(&name)?;
    let key = key
        .map(String::from)
        .or_else(|| v.tab.as_ref().and_then(|t| t.key.clone()))
        .map(Key::of);
    if !matches!(key, Some(Key::Plain(_))) {
        need_terminal(c, "luks open")?;
    }
    let dev = safety::stable_path(m, c.host, &v.kname);
    let mut p = Plan::new(format!("open {} as /dev/mapper/{name}", v.kname));
    let usable = key.as_ref().map(|k| k.unlock(&mut p));
    open_step(&mut p, &dev, &name, usable.as_deref());
    if let Some(k) = &key {
        k.forget(&mut p);
    }
    if v.tab.is_none() {
        p.warn(format!(
            "not in {CRYPTTAB}, so it stays locked after a reboot"
        ));
    }
    Ok(p)
}

fn plan_destroy(c: &Ctx, m: &Machine, v: &Luks, recursive: bool) -> Result<Plan, String> {
    refuse_in_use(m, v)?;
    let dev = safety::stable_path(m, c.host, &v.kname);
    let mut p = Plan::new(format!("destroy LUKS volume {} on {}", v.name(), v.kname));
    if let Some(o) = &v.open {
        p.run(&["cryptsetup", "close", o]);
    }
    p.run(&["cryptsetup", "erase", "-q", &dev]);
    p.run(&["wipefs", "-a", &dev]);
    if let Some(t) = &v.tab {
        p.push(Step::RemoveLines {
            path: CRYPTTAB.into(),
            field: t.name.clone(),
        });
    }
    p.destroys.push(format!(
        "the key slots and header of {}: its data can't be read again (only with a header backup)",
        v.kname
    ));
    // While open, what's inside is visible: a filesystem, a PV, a pool member.
    let inside: Vec<super::Content> = v
        .open_kname
        .as_ref()
        .and_then(|k| m.block.devs.get(k))
        .and_then(|d| d.fstype.clone())
        .map(|fs| super::Content {
            name: format!("{fs} on /dev/mapper/{}", v.name()),
            kind: "filesystem".into(),
            used: None,
        })
        .into_iter()
        .collect();
    super::guard_contents(c, &mut p, &v.name(), &inside, recursive)?;
    p.confirm_word = Some(v.name());
    Ok(p)
}

fn plan_key(c: &Ctx, v: &Luks, k: &KeyCmd) -> Result<Plan, String> {
    let dev = format!("/dev/{}", v.kname);
    let tab_key = v.tab.as_ref().and_then(|t| t.key.clone());
    let (action, mut argv, asks) = match k {
        KeyCmd::Add {
            key_file,
            unlock_key_file,
            ..
        } => {
            // A passphrase-protected key can't be read as it is: ask instead.
            let unlock = unlock_key_file
                .clone()
                .or(tab_key)
                .filter(|k| !k.ends_with(".enc"));
            let mut a = vec!["cryptsetup".to_string(), "luksAddKey".into()];
            if let Some(u) = &unlock {
                a.extend(["--key-file".into(), u.clone()]);
            }
            a.push(dev.clone());
            if let Some(n) = key_file {
                a.push(n.clone());
            }
            let what = key_file
                .as_ref()
                .map(|f| format!("key file {f}"))
                .unwrap_or_else(|| "a passphrase".into());
            (
                format!("add {what} to {}", v.name()),
                a,
                unlock.is_none() || key_file.is_none(),
            )
        }
        KeyCmd::Remove { key_file, .. } => {
            let (slots, _) = dump(c, &v.kname);
            match slots {
                Some(n) if n <= 1 => {
                    return Err(format!(
                        "{} has only one key; removing it would lock the data away for good. Add another first: bp luks key add {}",
                        v.name(),
                        v.name()
                    ));
                }
                None => {
                    return Err(format!(
                        "can't count the key slots of {} (cryptsetup luksDump), so bp won't remove one",
                        v.name()
                    ));
                }
                _ => {}
            }
            if key_file.is_some() && key_file == &tab_key {
                return Err(format!(
                    "{CRYPTTAB} unlocks {} with {}; removing that key would leave it locked at boot",
                    v.name(),
                    key_file.as_deref().unwrap_or_default()
                ));
            }
            let mut a = vec![
                "cryptsetup".to_string(),
                "luksRemoveKey".into(),
                dev.clone(),
            ];
            if let Some(f) = key_file {
                a.push(f.clone());
            }
            (
                format!("remove a key from {}", v.name()),
                a,
                key_file.is_none(),
            )
        }
        KeyCmd::Change {
            key_file,
            new_key_file,
            ..
        } => {
            let mut a = vec!["cryptsetup".to_string(), "luksChangeKey".into()];
            if let Some(o) = key_file {
                a.extend(["--key-file".into(), o.clone()]);
            }
            a.push(dev.clone());
            if let Some(n) = new_key_file {
                a.push(n.clone());
            }
            (
                format!("change a key of {}", v.name()),
                a,
                key_file.is_none() || new_key_file.is_none(),
            )
        }
        KeyCmd::Create { .. } | KeyCmd::Ls => unreachable!(),
    };
    let mut p = Plan::new(action);
    if asks {
        need_terminal(c, "this")?;
        if matches!(
            k,
            KeyCmd::Add { key_file: None, .. }
                | KeyCmd::Change {
                    new_key_file: None,
                    ..
                }
        ) {
            argv.insert(2, "--verify-passphrase".into());
        }
        p.push(Step::Prompt { argv });
    } else {
        p.run(&argv);
    }
    if matches!(k, KeyCmd::Remove { .. } | KeyCmd::Change { .. }) {
        if let Some(t) = &v.tab {
            if t.key.is_some() {
                p.warn(format!(
                    "{CRYPTTAB} unlocks it with {}; make sure that key still works",
                    t.key.as_deref().unwrap_or_default()
                ));
            }
        }
    }
    Ok(p)
}

#[cfg(test)]
mod tests {

    #[test]
    fn unlock_modes() {
        let plain = Key::of("/etc/blockplane/keys/media.key".into());
        let locked = Key::of("/etc/blockplane/keys/vault.key.enc".into());
        assert_eq!(
            tab_line("a", "U", Some(&plain)),
            "a UUID=U /etc/blockplane/keys/media.key luks,nofail"
        );
        assert_eq!(
            tab_line("b", "U", Some(&locked)),
            "b UUID=U /etc/blockplane/keys/vault.key.enc luks,noauto,nofail"
        );
        assert_eq!(tab_line("c", "U", None), "c UUID=U none luks,noauto,nofail");
        let mut p = Plan::new("t");
        assert_eq!(locked.unlock(&mut p), "/run/blockplane/vault.key");
        // Asked once per run, however many volumes use it.
        locked.unlock(&mut p);
        assert_eq!(
            p.steps
                .iter()
                .filter(|s| matches!(s, Step::Prompt { .. }))
                .count(),
            1
        );
        locked.forget(&mut p);
        assert!(p.render().contains("$ shred -u /run/blockplane/vault.key"));
    }

    use super::*;

    #[test]
    fn crypttab() {
        let t = parse_crypttab(
            "# name dev key opts\nsdf_crypt UUID=1234 /root/k luks,nofail\nhome /dev/sdb2 none luks\n\nswap /dev/sdc1 /dev/urandom swap\n",
        );
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].name, "sdf_crypt");
        assert_eq!(t[0].device, "UUID=1234");
        assert_eq!(t[0].key.as_deref(), Some("/root/k"));
        assert_eq!(t[1].key, None);
        assert_eq!(t[1].options, "luks");
    }

    #[test]
    fn names() {
        assert!(valid_name("sdf_crypt").is_ok());
        assert!(valid_name("a b").is_err());
        assert!(valid_name("").is_err());
    }
}
