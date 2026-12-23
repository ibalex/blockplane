//! What the main screen offers on each array, disk, volume and snapshot. Every
//! action runs real bp commands: their dry run is shown first, with the typed name when
//! they erase data, so this screen adds no new way to lose data. What each row offers
//! is worked out here, once per read.

use super::DiskRow;
use crate::model::{Array, Backend, DiskNode, Inventory, Member, Volume};

/// What a menu entry does.
#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    /// A new array from free disks (the setup screens).
    New,
    /// The same, with this disk already ticked.
    NewWith(String),
    /// Add volumes (false) or only schedules (true) to an array: its position in
    /// `Home::arrays`.
    Add(usize, bool),
    /// Show what the commands would do, ask, then run them (without the leading `bp`).
    Run(String, Vec<Vec<String>>),
    /// The same, asking each question in turn (y to each) instead of one y or a
    /// typed name: a rollback, then each newer snapshot it destroys.
    Steps(String, Vec<Vec<String>>, Vec<String>),
    /// A question whose default is yes (Enter alone), each answer with its own
    /// command: a Btrfs rollback, "Snapshot current data before rolling back?";
    /// no leads to the other command and its own question.
    Either(String, Branch, Branch),
    /// Run this command at once, no question, and keep its output window open to the
    /// end (it only reads: a job's output).
    Show(String, Vec<String>),
    /// Ask for a line of text first (a size, properties, retention).
    Input(Input),
    /// A second menu (which disk, which array, which pool).
    Sub(String, Vec<Item>),
}

/// One answer of an Act::Either: its command and the question asked with it.
#[derive(Debug, Clone, PartialEq)]
pub struct Branch {
    pub cmd: Vec<String>,
    pub ask: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InputMode {
    /// The text is one argument.
    One,
    /// Each word is an argument (PROP=VALUE ...).
    Words,
    /// `24h 7d 4w 6m` becomes --keep-hourly 24 --keep-daily 7 ...
    Keep,
    /// A mount point: `--mount PATH`, or nothing when left empty (not mounted).
    Mount,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    pub what: String,
    pub prompt: String,
    pub init: String,
    pub prefix: Vec<String>,
    pub suffix: Vec<String>,
    pub mode: InputMode,
}

impl Input {
    /// The command for the typed text, or what is wrong with it.
    pub fn command(&self, text: &str) -> Result<Vec<String>, String> {
        let t = text.trim();
        if t.is_empty() && self.mode != InputMode::Mount {
            return Err("nothing typed".into());
        }
        let mut cmd = self.prefix.clone();
        match self.mode {
            InputMode::Mount if t.is_empty() => {}
            InputMode::Mount => {
                if !t.starts_with('/') {
                    return Err("the mount point must be a full path (/mnt/disk3)".into());
                }
                cmd.push("--mount".into());
                cmd.push(t.to_string());
            }
            InputMode::One => cmd.push(t.to_string()),
            InputMode::Words => cmd.extend(t.split_whitespace().map(String::from)),
            InputMode::Keep => {
                let k = super::parse_keep(t)?;
                for (flag, v) in [
                    "--keep-hourly",
                    "--keep-daily",
                    "--keep-weekly",
                    "--keep-monthly",
                ]
                .iter()
                .zip(k)
                {
                    if v > 0 {
                        cmd.extend([flag.to_string(), v.to_string()]);
                    }
                }
            }
        }
        cmd.extend(self.suffix.iter().cloned());
        Ok(cmd)
    }
}

/// A menu entry: its shortcut on the screen (' ' for none), label, action.
pub type Item = (char, String, Act);

#[derive(Debug, Clone, Default)]
pub struct VolView {
    pub name: String,
    /// The name bp's commands use: `tank/media`, a subvolume `@data`, an LV `root`.
    pub full: String,
    /// dataset, zvol, subvolume, lv, mergerfs, partition, ...
    pub kind: String,
    /// The array's own top volume (pool root dataset, Btrfs top level, mergerfs mount).
    pub own: bool,
    pub used: String,
    pub size: String,
    pub mount: String,
    pub fs: String,
    pub actions: Vec<Item>,
}

impl VolView {
    /// The name people see: the full name, except a Btrfs top level ("/"), which
    /// shows its mount (or "top level" when it has none).
    pub fn shown(&self) -> String {
        if self.full == "/" || self.full.is_empty() {
            if self.mount.starts_with('/') {
                self.mount.clone()
            } else {
                "top level".into()
            }
        } else {
            self.full.clone()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DiskView {
    pub name: String,
    pub model: String,
    pub size: String,
    pub state: String,
    pub serial: String,
    /// A free disk with nothing on it.
    pub blank: bool,
    /// Failed, faulty, missing, offline: a problem now.
    pub bad: bool,
    pub actions: Vec<Item>,
}

#[derive(Debug, Clone, Default)]
pub struct SnapRow {
    /// A dataset or subvolume (heading), or one of its snapshots.
    pub heading: bool,
    pub name: String,
    pub when: String,
    pub used: String,
    /// Unix time it was taken, and the space it holds alone (bytes), when known.
    pub created: Option<i64>,
    pub bytes: Option<u64>,
    /// bp made it (bp-<backend>-<label>-<stamp>), and the label (the job's id).
    pub managed: bool,
    pub label: Option<String>,
    /// The live data is based on it (marked in the list).
    pub base: bool,
    /// "zfs" or "btrfs".
    pub backend: &'static str,
    pub actions: Vec<Item>,
}

#[derive(Debug, Clone, Default)]
pub struct SchedView {
    pub id: String,
    pub task: String,
    pub target: String,
    pub when: String,
    /// From systemd: next and last run (unix time), and the last run's result
    /// (`success`, `exit-code`, ...; empty: never ran or not installed).
    pub next: Option<i64>,
    pub last: Option<i64>,
    pub result: String,
    /// Running now: since when (unix; 0 = unknown), and the last "NN%" it printed.
    pub running: Option<i64>,
    pub progress: Option<String>,
}

impl SchedView {
    /// Take systemd's view of the job.
    pub fn set_state(&mut self, j: &crate::ops::schedule::JobState) {
        self.next = j.next;
        self.last = j.last;
        self.result = j.result.clone();
        self.running = j.running;
        self.progress = j.progress.clone();
    }
}

/// Put fresh job states into every list of jobs the screen has.
pub fn set_job_states(
    h: &mut Home,
    states: &std::collections::HashMap<String, crate::ops::schedule::JobState>,
) {
    let all = h
        .scheds
        .iter_mut()
        .chain(h.arrays.iter_mut().flat_map(|a| a.scheds.iter_mut()))
        .chain(h.disks.iter_mut().flat_map(|a| a.scheds.iter_mut()));
    for s in all {
        if let Some(j) = states.get(&s.id) {
            s.set_state(j);
        }
    }
}

/// What the screen needs to judge an array: health, layout, space.
#[derive(Debug, Clone, Default)]
pub struct Info {
    pub health: crate::model::Health,
    pub problems: Vec<String>,
    pub backends: Vec<Backend>,
    pub size: Option<u64>,
    pub used: Option<u64>,
    /// `bp scrub` works on it.
    pub scrubs: bool,
    pub mount: Option<String>,
    /// A rebuild running now, in words.
    pub rebuild: Option<String>,
    pub last_scrub_time: Option<i64>,
    pub scrub_errors: Option<u64>,
    pub last_sync_time: Option<i64>,
    /// `raidz1, 3 disks`, `single`, ...
    pub layout: String,
}

#[derive(Debug, Clone, Default)]
pub struct ArrayView {
    /// Index into `App::arrays` (adding volumes or schedules).
    pub idx: usize,
    pub name: String,
    /// In full words: the kind for the selector (`mergerfs + SnapRAID`), then the
    /// status line (`4 disks · 7.2T usable · 3.1T free · healthy`).
    pub head: [String; 2],
    pub vols: Vec<VolView>,
    pub snaps: Vec<SnapRow>,
    pub disks: Vec<DiskView>,
    pub scheds: Vec<SchedView>,
    /// What the array itself offers (in the list): scrub, add a disk, destroy, ...
    pub actions: Vec<Item>,
    pub info: Info,
}

#[derive(Debug, Clone, Default)]
pub struct Home {
    pub arrays: Vec<ArrayView>,
    /// Blank disks no array uses (one "Free disks" choice).
    pub free: Vec<DiskView>,
    /// Disks no array uses that hold something (partitions, a filesystem): each its
    /// own choice, until wiped. Shaped like an array: the disk's filesystems as
    /// volumes, the disk itself under Disks, its actions (wipe, zero, mount).
    pub disks: Vec<ArrayView>,
    /// On "Free disks" in the list: import, assemble, unlock.
    pub global: Vec<Item>,
    /// Every schedule (job) of this box, with its timer.
    pub scheds: Vec<SchedView>,
    /// ZFS dataset -> space all its snapshots hold together (usedbysnapshots).
    pub snap_totals: std::collections::HashMap<String, u64>,
    pub now: i64,
}

/// What `load` reads besides the inventory.
#[derive(Debug, Clone, Default)]
pub struct Extra {
    pub scheds: Vec<SchedView>,
    /// Mount points `bp volume unmount` left in /etc/fstab as comments: (path, source
    /// device as found, options), so Mount can bring each back.
    pub unmounted: Vec<(String, String, String)>,
    /// ("zfs"/"btrfs", target, snapshots).
    pub snaps: Vec<(&'static str, String, Vec<crate::ops::snapshot::Snap>)>,
    /// ZFS pools `zpool import` could import.
    pub importable: Vec<String>,
    /// md arrays in mdadm.conf that aren't running.
    pub assemble: Vec<String>,
    /// crypttab entries that are locked.
    pub locked: usize,
    pub now: i64,
    /// Array -> a running resilver/rebuild in words (`resilver 37.2%, 01:30:00 left`).
    pub rebuilds: std::collections::HashMap<String, String>,
    /// Schedule id -> its timer: next run, last run, last result.
    pub timers: std::collections::HashMap<String, crate::ops::schedule::JobState>,
    pub snap_totals: std::collections::HashMap<String, u64>,
}

pub fn argv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// A menu entry that runs bp commands: the short action name the menu shows, and the
/// full description (naming the item) the confirm window shows.
/// The menu shows the action alone; any "(...)" explanation goes only in the window
/// that opens after it, which shows `what`.
fn run(key: char, short: &str, what: String, cmds: Vec<Vec<String>>) -> Item {
    let short = short.split(" (").next().unwrap_or(short);
    (key, short.to_string(), Act::Run(what, cmds))
}

/// A choice in a second menu (which disk, which array): it names the choice itself.
fn pick(label: String, cmds: Vec<Vec<String>>) -> Item {
    (' ', label.clone(), Act::Run(label, cmds))
}

/// The commands that destroy an array, or None when bp has no destroy for it.
pub fn destroy_cmds(a: &Array) -> Option<Vec<Vec<String>>> {
    let n = a.name.as_str();
    let mp = a.mountpoint.as_deref().unwrap_or(n);
    Some(match a.backends.as_slice() {
        [Backend::Zfs] => vec![argv(&["zfs", "pool", "destroy", n])],
        [Backend::Btrfs] => vec![argv(&["btrfs", "destroy", n])],
        [Backend::Lvm] => vec![argv(&["lvm", "vg", "destroy", n])],
        [Backend::Mdadm] => vec![argv(&["mdadm", "destroy", n])],
        [Backend::Mergerfs, Backend::Snapraid] => vec![
            argv(&["snapraid", "destroy"]),
            argv(&["mergerfs", "destroy", mp]),
        ],
        [Backend::Mergerfs] => vec![argv(&["mergerfs", "destroy", mp])],
        [Backend::Snapraid] => vec![argv(&["snapraid", "destroy"])],
        _ => return None,
    })
}

/// Full words: `ZFS raidz1`, `md RAID 5 + LVM`, `mergerfs + SnapRAID`.
fn long_kind(a: &Array) -> (String, Vec<String>) {
    let mut parts: Vec<&str> = a.layout.split(", ").collect();
    let level = parts
        .first()
        .filter(|p| !p.contains(' ') && !p.is_empty())
        .map(|p| p.to_string());
    if level.is_some() {
        parts.remove(0);
    }
    let level = level.map(|l| match l.strip_prefix("raid") {
        Some(n) if !n.starts_with('z') && a.backends != [Backend::Zfs] => format!("RAID {n}"),
        _ => l,
    });
    let word = |b: &Backend| match b {
        Backend::Zfs => "ZFS",
        Backend::Mdadm => "md",
        Backend::Lvm => "LVM",
        Backend::Btrfs => "Btrfs",
        Backend::Mergerfs => "mergerfs",
        Backend::Snapraid => "SnapRAID",
    };
    let mut words: Vec<String> = a.backends.iter().map(|b| word(b).to_string()).collect();
    if let (Some(l), Some(first)) = (level, words.first_mut()) {
        first.push_str(&format!(" {l}"));
    }
    words.extend(a.layers.iter().map(|l| match l.as_str() {
        "luks" => "LUKS".to_string(),
        "btrfs" => "Btrfs".to_string(),
        "lvm" => "LVM".to_string(),
        o => o.to_string(),
    }));
    (
        words.join(" + "),
        parts.iter().map(|p| p.to_string()).collect(),
    )
}

fn short(a: &Array) -> String {
    let mut w: Vec<&str> = a
        .backends
        .iter()
        .map(|b| match b {
            Backend::Mdadm => "md",
            Backend::Mergerfs => "mfs",
            Backend::Snapraid => "sr",
            b => b.as_str(),
        })
        .collect();
    w.extend(a.layers.iter().map(|s| s.as_str()));
    w.join("+")
}

/// Whether `bp scrub` works on it.
fn scrubs(a: &Array) -> bool {
    matches!(
        a.backends.as_slice(),
        [Backend::Zfs] | [Backend::Mdadm] | [Backend::Btrfs] | [.., Backend::Snapraid]
    )
}

/// Mount points that make an array part of this box's system: bp won't destroy it.
const SYSTEM_MOUNTS: &[&str] = &[
    "/",
    "/boot",
    "/boot/efi",
    "/usr",
    "/var",
    "/home",
    "swap",
    "[SWAP]",
];

fn system_vol(v: &Volume) -> bool {
    v.mountpoint
        .as_deref()
        .is_some_and(|m| SYSTEM_MOUNTS.contains(&m))
        || v.fs.as_deref() == Some("swap")
}

/// The array's own top volume (the pool's root dataset, the Btrfs top level, the
/// mergerfs mount), which goes with the array rather than being a row of its own.
fn own(a: &Array, v: &Volume) -> bool {
    match a.backends.as_slice() {
        [Backend::Zfs] => v.name == a.name,
        // A mergerfs pool's mount is its one volume: listed, not hidden.
        _ => v.name.trim_matches('/').is_empty(),
    }
}

fn mounted(v: &Volume) -> bool {
    v.mountpoint.as_deref().is_some_and(|m| m.starts_with('/'))
}

/// Where bp unmounted this volume from, if it did (its commented fstab line).
fn remembered(a: &Array, v: &Volume, x: &Extra) -> Option<String> {
    let sub = v.name.trim_matches('/');
    let mapper = |vg: &str, lv: &str| {
        format!(
            "/dev/mapper/{}-{}",
            vg.replace('-', "--"),
            lv.replace('-', "--")
        )
    };
    x.unmounted
        .iter()
        .find(|(path, src, opts)| match v.kind.as_str() {
            "subvolume" => opts.split(',').any(|o| {
                o.strip_prefix("subvol=")
                    .is_some_and(|s| s.trim_matches('/') == sub)
            }),
            "lv" => {
                *src == format!("/dev/{}/{}", a.name, v.name) || *src == mapper(&a.name, &v.name)
            }
            "mergerfs" => *path == v.name,
            _ => *src == v.name,
        })
        .map(|(path, _, _)| path.clone())
}

/// Unmount a mounted volume, or mount it again where bp unmounted it from (every
/// kind, not only ZFS). Its fstab line is commented out and
/// restored, so it stays as left over a reboot.
fn mount_item(a: &Array, v: &Volume, x: &Extra) -> Vec<Item> {
    let name = v
        .name
        .strip_prefix(&format!("{}/", a.name))
        .unwrap_or(&v.name);
    match &v.mountpoint {
        Some(mp) if mp.starts_with('/') => vec![
            run(
                'u',
                "Unmount",
                format!(
                    "Unmount {name} from {mp} (its /etc/fstab line is commented out until Mount)"
                ),
                vec![argv(&["volume", "unmount", mp])],
            ),
            change_mount(name, mp),
        ],
        // A pool is found from its fstab line, live or commented: its path is it.
        _ => {
            let old = if v.kind == "mergerfs" {
                Some(v.name.clone())
            } else {
                remembered(a, v, x)
            };
            old.map(|mp| {
                vec![(
                    'm',
                    "Mount".to_string(),
                    Act::Input(Input {
                        what: format!("mount {name}"),
                        prompt: format!("Mount at (Enter keeps {mp})"),
                        init: mp.clone(),
                        prefix: argv(&["volume", "mount", &mp, "--at"]),
                        suffix: vec![],
                        mode: InputMode::One,
                    }),
                )]
            })
            .unwrap_or_default()
        }
    }
}

/// Move a mounted volume elsewhere in one step (a common change).
fn change_mount(name: &str, mp: &str) -> Item {
    (
        'c',
        "Change Mount".to_string(),
        Act::Input(Input {
            what: format!("move {name} to another mount point"),
            prompt: "Mount at".into(),
            init: mp.to_string(),
            prefix: argv(&["volume", "move", mp]),
            suffix: vec![],
            mode: InputMode::One,
        }),
    )
}

fn volume_actions(a: &Array, v: &Volume, x: &Extra) -> Vec<Item> {
    let full = v.name.as_str();
    let sub = v.name.trim_matches('/');
    let mut out = vec![];
    if v.kind != "dataset" && v.kind != "zvol" && !system_vol(v) {
        out.extend(mount_item(a, v, x));
    }
    match v.kind.as_str() {
        "dataset" => {
            out.push((
                'p',
                "Set Properties".to_string(),
                Act::Input(Input {
                    what: format!("set properties of {full}"),
                    prompt: "PROP=VALUE ... (compression=zstd quota=1T recordsize=1M)".into(),
                    init: String::new(),
                    prefix: argv(&["zfs", "dataset", "set", full]),
                    suffix: vec![],
                    mode: InputMode::Words,
                }),
            ));
            if mounted(v) {
                out.push(run(
                    'u',
                    "Unmount",
                    format!("Unmount {full}"),
                    vec![argv(&["zfs", "dataset", "unmount", full])],
                ));
                if let Some(mp) = v.mountpoint.as_deref() {
                    out.push(change_mount(full, mp));
                }
            } else {
                out.push(run(
                    'm',
                    "Mount",
                    format!("Mount {full}"),
                    vec![argv(&["zfs", "dataset", "mount", full])],
                ));
            }
        }
        "zvol" => out.push((
            'z',
            "Resize".to_string(),
            Act::Input(Input {
                what: format!("resize {full}"),
                prompt: "New size (60G, 1T; smaller needs --shrink after it)".into(),
                init: String::new(),
                prefix: argv(&["zfs", "volume", "resize", full]),
                suffix: vec![],
                mode: InputMode::Words,
            }),
        )),
        "lv" => out.push((
            'z',
            "Resize".to_string(),
            Act::Input(Input {
                what: format!("resize {}/{full}", a.name),
                prompt: "New size (100G, 2T, or max for all free space; ext4 can shrink)".into(),
                init: String::new(),
                prefix: argv(&["lvm", "lv", "resize", &format!("{}/{full}", a.name)]),
                suffix: vec![],
                mode: InputMode::One,
            }),
        )),
        "subvolume" if !mounted(v) && remembered(a, v, x).is_none() => out.push((
            'm',
            "Mount".to_string(),
            Act::Input(Input {
                what: format!("mount subvolume {sub}"),
                prompt: "Mount at (added to /etc/fstab)".into(),
                init: format!("/srv/{}", sub.trim_start_matches('@')),
                prefix: argv(&["btrfs", "mount", &a.name]),
                suffix: argv(&["--subvol", sub]),
                mode: InputMode::One,
            }),
        )),
        _ => {}
    }
    let destroy = match v.kind.as_str() {
        "dataset" => Some(argv(&["zfs", "dataset", "destroy", full])),
        "zvol" => Some(argv(&["zfs", "volume", "destroy", full])),
        "subvolume" => Some(argv(&["btrfs", "subvolume", "delete", &a.name, sub])),
        "lv" => Some(argv(&[
            "lvm",
            "lv",
            "remove",
            &format!("{}/{}", a.name, v.name),
        ])),
        _ => None,
    };
    if let Some(cmd) = destroy.filter(|_| !system_vol(v)) {
        let name = v.name.strip_prefix(&format!("{}/", a.name)).unwrap_or(sub);
        out.push(run(
            'd',
            "Destroy Volume",
            format!("Destroy {name}"),
            vec![cmd],
        ));
    }
    out
}

fn leaves<'a>(n: &'a DiskNode, out: &mut Vec<&'a Member>) {
    match n {
        DiskNode::Group { children, .. } => children.iter().for_each(|c| leaves(c, out)),
        DiskNode::Member(m) => out.push(m),
    }
}

/// "Replace NAME": a menu of the blank disks big enough to take its place.
fn replace_item(a: &Array, m: &Member, name: &str, old: &str, blank: &[&DiskRow]) -> Option<Item> {
    let need = m.size.unwrap_or(0);
    let items: Vec<Item> = blank
        .iter()
        .filter(|d| d.size >= need)
        .map(|d| {
            pick(
                format!(
                    "{} ({} {} {})",
                    d.name,
                    crate::render::size(d.size),
                    d.kind,
                    d.model
                ),
                vec![argv(&["replace", &a.name, old, &d.name])],
            )
        })
        .collect();
    (!items.is_empty()).then(|| {
        (
            'r',
            "Replace".to_string(),
            Act::Sub(format!("Replace {name} with which disk"), items),
        )
    })
}

fn disk_actions(a: &Array, m: &Member, name: &str, blank: &[&DiskRow]) -> Vec<Item> {
    let n = a.name.as_str();
    // ZFS takes the disk (sdc); md and Btrfs name the member device (sdc1).
    let zdev = m
        .disk
        .clone()
        .or(m.device.clone())
        .unwrap_or(m.name.clone());
    let dev = m
        .device
        .clone()
        .or(m.disk.clone())
        .unwrap_or(m.name.clone());
    let st = m.state.to_lowercase();
    let mut out = vec![];
    let replace = |out: &mut Vec<Item>, old: &str| {
        if let Some(it) = replace_item(a, m, name, old, blank) {
            out.push(it);
        }
    };
    match a.backends.as_slice() {
        [Backend::Zfs] => {
            if st == "offline" {
                out.push(run(
                    'o',
                    "Bring Online",
                    format!("Bring {name} online"),
                    vec![argv(&["disk", "online", n, &zdev])],
                ));
            } else if m.health == crate::model::Health::Ok {
                out.push(run(
                    'o',
                    "Take Offline",
                    format!("Take {name} offline"),
                    vec![argv(&["disk", "offline", n, &zdev])],
                ));
            }
            replace(&mut out, &zdev);
        }
        [Backend::Mdadm] => {
            if st == "missing" {
                // An empty slot: Repair (on the array) fills it.
            } else if matches!(st.as_str(), "faulty" | "spare" | "removed") {
                out.push(run(
                    'd',
                    "Remove From Array",
                    format!("Remove {name} from {n}"),
                    vec![argv(&["mdadm", "remove", n, &dev])],
                ));
            } else {
                out.push(run(
                    'o',
                    "Take Offline (fail and remove it)",
                    format!("Take {name} offline (fail and remove it)"),
                    vec![argv(&["disk", "offline", n, &dev])],
                ));
            }
            if st != "missing" && st != "spare" {
                replace(&mut out, &dev);
            }
        }
        [Backend::Btrfs] => {
            out.push(run(
                'd',
                "Remove (its data moves to the others)",
                format!("Remove {name} (its data moves to the others)"),
                vec![argv(&["btrfs", "device", "remove", n, &dev])],
            ));
            replace(&mut out, &dev);
        }
        [Backend::Lvm] => replace(&mut out, &dev),
        b if b.contains(&Backend::Snapraid) || b.contains(&Backend::Mergerfs) => {
            let path = m.name.rsplit(' ').next().unwrap_or(&m.name);
            if b.contains(&Backend::Mergerfs) && m.state == "data" {
                let pool = a.mountpoint.as_deref().unwrap_or(n);
                out.push(run(
                    'd',
                    "Take Out of the Pool (its files stay on it)",
                    format!("Take {path} out of the pool (its files stay on it)"),
                    vec![argv(&["mergerfs", "branch", "remove", pool, path])],
                ));
            }
            if b.contains(&Backend::Snapraid) {
                replace(&mut out, path);
            }
        }
        _ => {}
    }
    out
}

/// The command that adds disk `d` to the array, or None when bp can't.
fn add_disk_cmds(a: &Array, d: &str) -> Option<Vec<Vec<String>>> {
    let n = a.name.as_str();
    let mp = a.mountpoint.as_deref().unwrap_or(n);
    Some(match a.backends.as_slice() {
        [Backend::Zfs] => vec![argv(&["zfs", "pool", "attach", n, d])],
        [Backend::Mdadm] => vec![argv(&["mdadm", "add", n, d])],
        [Backend::Btrfs] => vec![argv(&["btrfs", "device", "add", n, d])],
        [Backend::Lvm] => vec![argv(&["lvm", "vg", "extend", n, d])],
        [Backend::Mergerfs] => vec![argv(&["mergerfs", "branch", "add", mp, d])],
        [Backend::Snapraid] => vec![argv(&["snapraid", "disk", "add", d])],
        [Backend::Mergerfs, Backend::Snapraid] => {
            // SnapRAID formats and mounts it at the next /mnt/diskN, then the pool takes it.
            let mut ms = vec![];
            a.disks.iter().for_each(|x| leaves(x, &mut ms));
            let used: Vec<&str> = ms
                .iter()
                .filter_map(|m| m.name.rsplit(' ').next())
                .collect();
            let next = (1..)
                .map(|i| format!("/mnt/disk{i}"))
                .find(|p| !used.contains(&p.as_str()))
                .unwrap_or_default();
            vec![
                argv(&["snapraid", "disk", "add", d, "--mount", &next]),
                argv(&["mergerfs", "branch", "add", mp, &next]),
            ]
        }
        _ => return None,
    })
}

fn expand_cmd(a: &Array) -> Option<Vec<String>> {
    let n = a.name.as_str();
    Some(match a.backends.as_slice() {
        [Backend::Zfs] => argv(&["zfs", "pool", "expand", n]),
        [Backend::Btrfs] => argv(&["btrfs", "resize", n]),
        [Backend::Mdadm] => argv(&["mdadm", "grow", n, "--max-size"]),
        _ => return None,
    })
}

fn sz(v: Option<u64>) -> String {
    v.map(crate::render::size).unwrap_or_else(|| "-".into())
}

/// Whether a schedule belongs to this array.
fn sched_of(a: &Array, s: &SchedView) -> bool {
    if s.task.starts_with("snapraid-") {
        return a.backends.contains(&Backend::Snapraid);
    }
    let t = s.target.as_str();
    t == a.name
        || t.starts_with(&format!("{}/", a.name))
        || a.volumes
            .iter()
            .filter_map(|v| v.mountpoint.as_deref())
            .any(|m| m != "/" && (t == m || t.starts_with(&format!("{m}/"))))
        || ((t.is_empty() || t == "all") && matches!(s.task.as_str(), "check" | "scrub"))
}

/// Whether a snapshot target (dataset, or Btrfs mount point) is on this array.
fn snap_target_of(a: &Array, backend: &str, t: &str) -> bool {
    match (backend, a.backends.as_slice()) {
        ("zfs", [Backend::Zfs]) => t == a.name || t.starts_with(&format!("{}/", a.name)),
        ("btrfs", _) if a.backends == [Backend::Btrfs] || a.layers.iter().any(|l| l == "btrfs") => {
            a.volumes.iter().any(|v| v.mountpoint.as_deref() == Some(t))
        }
        _ => false,
    }
}

fn snap_rows(a: &Array, x: &Extra) -> Vec<SnapRow> {
    let mut rows = vec![];
    for (b, t, snaps) in x.snaps.iter().filter(|(b, t, _)| snap_target_of(a, b, t)) {
        rows.push(SnapRow {
            heading: true,
            name: t.clone(),
            when: match snaps.len() {
                1 => "1 snapshot".to_string(),
                n => format!("{n} snapshots"),
            },
            used: x
                .snap_totals
                .get(t)
                .map(|b| crate::render::size(*b))
                .unwrap_or_default(),
            created: None,
            bytes: x.snap_totals.get(t).copied(),
            managed: false,
            label: None,
            base: false,
            backend: b,
            actions: vec![
                run(
                    'c',
                    "Take a Snapshot",
                    format!("Take a snapshot of {t}"),
                    vec![argv(&["snapshot", "create", b, t])],
                ),
                (
                    'p',
                    "Prune bp's Snapshots".to_string(),
                    Act::Input(Input {
                        what: format!("prune bp's snapshots of {t}"),
                        prompt: "Keep how many (24h 7d 4w 6m); manual, pre-rollback and other snapshots stay"
                            .into(),
                        init: "7d 4w".into(),
                        prefix: argv(&["snapshot", "prune", b, t]),
                        suffix: vec![],
                        mode: InputMode::Keep,
                    }),
                ),
            ],
        });
        for (i, s) in snaps.iter().enumerate().rev() {
            let id = s.id.as_str();
            // ZFS can only roll back past newer snapshots by destroying them; Btrfs
            // keeps them (they move over). Each gets its own question.
            let newer: Vec<String> = if *b == "zfs" {
                snaps[i + 1..].iter().map(|n| n.id.clone()).collect()
            } else {
                vec![]
            };
            let mut rollback = argv(&["snapshot", "rollback", b, id]);
            if !newer.is_empty() {
                rollback.push("--destroy-newer".into());
            }
            // Newest first: the live data since the newest snapshot,
            // then each newer snapshot down to (never including) the target.
            let name = |x: &str| x.rsplit('@').next().unwrap_or(x).to_string();
            let newest = newer.last().map(|n| name(n)).unwrap_or_else(|| name(id));
            let mut asks = vec![format!("Destroy data since {newest} snapshot?")];
            asks.extend(
                newer
                    .iter()
                    .rev()
                    .map(|n| format!("Destroy {} snapshot?", name(n))),
            );
            let roll = if *b == "btrfs" {
                // Btrfs jumps between snapshots: the current data is saved first
                // unless asked not to, then the data question.
                let since = match snaps.iter().find(|s| s.base) {
                    Some(base) => format!("Destroy data since {} snapshot?", base.name),
                    None => "Destroy the current data?".to_string(),
                };
                let mut discard = rollback.clone();
                discard.push("--discard-current".into());
                Act::Either(
                    "Snapshot Rollback".into(),
                    Branch {
                        cmd: rollback,
                        ask: "Snapshot current data before rolling back?".into(),
                    },
                    Branch {
                        cmd: discard,
                        ask: since,
                    },
                )
            } else {
                Act::Steps("Snapshot Rollback".into(), vec![rollback], asks)
            };
            rows.push(SnapRow {
                heading: false,
                name: s.name.clone(),
                when: s
                    .created
                    .map(|c| crate::timeutil::ago(x.now - c))
                    .unwrap_or_else(|| "-".into()),
                used: s.used.map(crate::render::size).unwrap_or_default(),
                created: s.created,
                bytes: s.used,
                managed: s.managed,
                label: s.label.clone(),
                base: s.base,
                backend: b,
                actions: vec![
                    ('b', "Roll Back".to_string(), roll),
                    run(
                        'k',
                        "Clone",
                        format!("Clone {} beside {t}", s.name),
                        vec![argv(&["snapshot", "clone", b, id])],
                    ),
                    run(
                        'd',
                        "Destroy Snapshot",
                        format!("Destroy snapshot {}", s.name),
                        vec![argv(&["snapshot", "destroy", b, id])],
                    ),
                ],
            });
        }
    }
    rows
}

pub fn build(inv: &Inventory, disks: &[DiskRow], x: &Extra) -> Home {
    let mut home = Home::default();
    let mut x = x.clone();
    for s in &mut x.scheds {
        if let Some(j) = x.timers.get(&s.id) {
            s.set_state(j);
        }
    }
    let x = &x;
    home.scheds = x.scheds.clone();
    home.snap_totals = x.snap_totals.clone();
    home.now = x.now;
    // The disks no array uses come first: "add a disk" offers the blank ones.
    let mut used: Vec<String> = vec![];
    for a in &inv.arrays {
        let mut ms = vec![];
        a.disks.iter().for_each(|n| leaves(n, &mut ms));
        used.extend(ms.iter().map(|m| {
            m.disk
                .clone()
                .unwrap_or_else(|| m.name.trim_start_matches("/dev/").to_string())
        }));
    }
    let free: Vec<&DiskRow> = disks
        .iter()
        .filter(|d| !d.why.as_deref().unwrap_or("").starts_with("in array"))
        .filter(|d| !used.contains(&d.name))
        .collect();
    let blank: Vec<&DiskRow> = free
        .iter()
        .copied()
        .filter(|d| d.why.is_none() && d.keep.is_none())
        .collect();

    for (i, a) in inv.arrays.iter().enumerate() {
        let system = a.volumes.iter().any(system_vol);
        let (kind, mut facts) = long_kind(a);
        if let Some(s) = a.size {
            facts.push(format!("{} usable", crate::render::size(s)));
        }
        if let (Some(s), Some(u)) = (a.size, a.used) {
            facts.push(format!("{} free", crate::render::size(s.saturating_sub(u))));
        }
        facts.push(match a.health {
            crate::model::Health::Ok => "healthy".to_string(),
            h => match a.problems.first() {
                Some(p) => format!("{}: {p}", h.as_str()),
                None => h.as_str().to_string(),
            },
        });
        if let Some(r) = x.rebuilds.get(&a.name) {
            facts.push(r.clone());
        }
        if system {
            facts.push("this box's system".into());
        }
        let head = [kind, facts.join(" · ")];
        let prefix = format!("{}/", a.name);
        // The array's own top volume first, then the others.
        let mut order: Vec<&Volume> = a.volumes.iter().filter(|v| own(a, v)).collect();
        order.extend(a.volumes.iter().filter(|v| !own(a, v)));
        let vols = order
            .into_iter()
            .map(|v| {
                let is_own = own(a, v);
                let mut actions = volume_actions(a, v, x);
                if is_own {
                    actions.retain(|i| i.0 != 'd');
                }
                VolView {
                    name: if is_own && a.backends != [Backend::Zfs] && v.kind != "mergerfs" {
                        "(top level)".to_string()
                    } else if is_own {
                        v.name.clone()
                    } else {
                        v.name.strip_prefix(&prefix).unwrap_or(&v.name).to_string()
                    },
                    full: v.name.clone(),
                    kind: v.kind.clone(),
                    own: is_own,
                    used: v.used.map(crate::render::size).unwrap_or_default(),
                    size: if v.kind == "zvol" {
                        format!("zvol {}", sz(v.size))
                    } else {
                        sz(v.size.or(v.used))
                    },
                    mount: v.mountpoint.clone().unwrap_or_else(|| "-".into()),
                    fs: v.fs.clone().unwrap_or_default(),
                    actions,
                }
            })
            .collect();
        let mut ms = vec![];
        a.disks.iter().for_each(|n| leaves(n, &mut ms));
        let dviews = ms
            .iter()
            .map(|m| {
                let name = m
                    .disk
                    .clone()
                    .unwrap_or_else(|| m.name.trim_start_matches("/dev/").to_string());
                DiskView {
                    model: m.model.clone().unwrap_or_else(|| "-".into()),
                    size: sz(m.size),
                    state: m.state.clone(),
                    serial: m.serial.clone().unwrap_or_else(|| "-".into()),
                    blank: false,
                    bad: m.health != crate::model::Health::Ok
                        || matches!(
                            m.state.to_lowercase().as_str(),
                            "faulty"
                                | "failed"
                                | "missing"
                                | "removed"
                                | "offline"
                                | "faulted"
                                | "unavail"
                                | "degraded"
                        ),
                    actions: disk_actions(a, m, &name, &blank),
                    name,
                }
            })
            .collect();
        // The array's own menu.
        let n = a.name.as_str();
        let mut actions = vec![];
        if scrubs(a) {
            actions.push(run(
                'R',
                "Scrub Now",
                format!("Scrub {n}"),
                vec![argv(&["scrub", n])],
            ));
            actions.push(run(
                ' ',
                "Stop the Running Scrub",
                format!("Stop a running scrub of {n}"),
                vec![argv(&["scrub", n, "--stop"])],
            ));
        }
        if a.health != crate::model::Health::Ok {
            actions.insert(
                0,
                run(
                    'r',
                    "Repair (say what is wrong, then fix it)",
                    format!("Repair {n} (say what is wrong, then fix it)"),
                    vec![argv(&["repair", n])],
                ),
            );
        }
        let adds: Vec<Item> = blank
            .iter()
            .filter_map(|d| {
                add_disk_cmds(a, &d.name).map(|c| {
                    pick(
                        format!(
                            "Add {} ({} {})",
                            d.name,
                            crate::render::size(d.size),
                            d.model
                        ),
                        c,
                    )
                })
            })
            .collect();
        if !adds.is_empty() && !system {
            actions.push((
                'a',
                "Add a Disk".to_string(),
                Act::Sub(format!("Add which disk to {n}"), adds),
            ));
        }
        if let Some(cmd) = expand_cmd(a) {
            actions.push(run(
                'e',
                "Grow to the Disks' Full Size",
                format!("Grow {n} to its disks' full size"),
                vec![cmd],
            ));
        }
        // ZFS on LUKS: lock = export the pool, then close each mapper.
        let mappers: Vec<&str> = ms
            .iter()
            .filter_map(|m| m.name.strip_prefix("/dev/mapper/"))
            .collect();
        if !system {
            match a.backends.as_slice() {
                [Backend::Zfs] => {
                    actions.push(run(
                        ' ',
                        "Export (unmount it, release its disks)",
                        format!("Export {n} (unmount it, release its disks)"),
                        vec![argv(&["zfs", "pool", "export", n])],
                    ));
                    if !mappers.is_empty() && mappers.len() == ms.len() {
                        let mut cmds = vec![argv(&["zfs", "pool", "export", n])];
                        cmds.extend(mappers.iter().map(|k| argv(&["luks", "close", k])));
                        actions.push(run(
                            ' ',
                            "Lock (export, close LUKS)",
                            format!("Lock {n} (export, close LUKS)"),
                            cmds,
                        ));
                    }
                }
                [Backend::Mdadm] if a.layers.is_empty() => actions.push(run(
                    ' ',
                    "Stop (its data stays on the disks)",
                    format!("Stop {n} (its data stays on the disks)"),
                    vec![argv(&["mdadm", "stop", n])],
                )),
                _ => {}
            }
        }
        if let Some(c) = destroy_cmds(a).filter(|_| !system) {
            actions.push(run('d', "Destroy Array", format!("Destroy {n}"), c));
        }
        home.arrays.push(ArrayView {
            idx: i,
            name: a.name.clone(),
            head,
            vols,
            snaps: snap_rows(a, x),
            disks: dviews,
            scheds: x
                .scheds
                .iter()
                .filter(|s| sched_of(a, s))
                .cloned()
                .collect(),
            actions,
            info: Info {
                health: a.health,
                problems: a.problems.clone(),
                backends: a.backends.clone(),
                size: a.size,
                used: a.used,
                scrubs: scrubs(a),
                mount: a.mountpoint.clone(),
                rebuild: x.rebuilds.get(&a.name).cloned(),
                last_scrub_time: a.last_scrub_time,
                scrub_errors: a.scrub_errors,
                last_sync_time: a.last_sync_time,
                layout: a.layout.clone(),
            },
        });
    }

    // The mount point offered when formatting: the next /mnt/diskN nobody uses.
    let mut taken: Vec<String> = inv
        .volumes
        .iter()
        .chain(inv.arrays.iter().flat_map(|a| a.volumes.iter()))
        .filter_map(|v| v.mountpoint.clone())
        .collect();
    for a in &inv.arrays {
        let mut ms = vec![];
        a.disks.iter().for_each(|n| leaves(n, &mut ms));
        taken.extend(
            ms.iter()
                .filter_map(|m| m.name.rsplit(' ').next().map(String::from)),
        );
    }
    taken.extend(free.iter().filter_map(|d| d.mounted.clone()));
    let next_mnt = (1..)
        .map(|i| format!("/mnt/disk{i}"))
        .find(|p| !taken.contains(p))
        .unwrap_or_default();
    for d in free {
        let system = d
            .why
            .as_deref()
            .unwrap_or("")
            .starts_with("this box's system");
        let is_blank = d.why.is_none() && d.keep.is_none();
        let state = match (&d.why, &d.keep) {
            (Some(w), _) => w.clone(),
            (None, Some(fs)) => match &d.mounted {
                Some(mp) => format!("{fs} at {mp}"),
                None => format!("{fs}, not mounted"),
            },
            (None, None) => "free".into(),
        };
        let mut actions = vec![];
        let k = d.name.as_str();
        if is_blank {
            // Pick the filesystem, then the mount point (empty: not mounted).
            let fses: Vec<Item> = crate::ops::format::FILESYSTEMS
                .iter()
                .map(|fs| {
                    let label = crate::ops::format::fs_label(fs).to_string();
                    (
                        ' ',
                        label,
                        Act::Input(Input {
                            what: format!("format {k} as {fs}"),
                            prompt: "Mount point (added to /etc/fstab; empty: don't mount)".into(),
                            init: next_mnt.clone(),
                            prefix: argv(&["disk", "format", k, "--fs", fs]),
                            suffix: vec![],
                            mode: InputMode::Mount,
                        }),
                    )
                })
                .collect();
            actions.push((
                'f',
                "Format".to_string(),
                Act::Sub(format!("Format {k} as"), fses),
            ));
            let adds: Vec<Item> = inv
                .arrays
                .iter()
                .filter(|a| !a.volumes.iter().any(system_vol))
                .filter_map(|a| {
                    add_disk_cmds(a, k)
                        .map(|c| pick(format!("Add {k} to {} ({})", a.name, short(a)), c))
                })
                .collect();
            if !adds.is_empty() {
                actions.push((
                    'a',
                    "Add to an Array".to_string(),
                    Act::Sub(format!("Add {k} to which array"), adds),
                ));
            }
        }
        if !is_blank && d.mounted.is_none() && d.keep.is_some() {
            actions.push(run(
                'm',
                "Mount (at the next /mnt/diskN, added to fstab)",
                format!("Mount {k} (at the next /mnt/diskN, added to fstab)"),
                vec![argv(&["disk", "mount", k])],
            ));
        }
        if !system {
            if !is_blank {
                actions.push(run(
                    'd',
                    "Wipe (erase partitions and signatures)",
                    format!("Wipe {k} (erase partitions and signatures)"),
                    vec![argv(&["disk", "wipe", k])],
                ));
            }
            actions.push(run(
                'z',
                "Zero (wipe, then write zeros over all of it; slow)",
                format!("Zero {k} (wipe, then write zeros over all of it; slow)"),
                vec![argv(&["disk", "wipe", k, "--zero"])],
            ));
        }
        let view = DiskView {
            name: d.name.clone(),
            model: d.model.clone(),
            size: crate::render::size(d.size),
            state: state.clone(),
            serial: d.serial.clone(),
            blank: is_blank,
            bad: false,
            actions: actions.clone(),
        };
        if is_blank {
            home.free.push(view);
            continue;
        }
        // Its filesystems (on the disk or its partitions).
        let on_it = |v: &&Volume| {
            let n = v.name.trim_start_matches("/dev/");
            n.strip_prefix(k).is_some_and(|r| {
                r.trim_start_matches('p')
                    .chars()
                    .all(|c| c.is_ascii_digit())
            })
        };
        let vols = inv
            .volumes
            .iter()
            .filter(on_it)
            .map(|v| VolView {
                name: v.name.trim_start_matches("/dev/").to_string(),
                full: v.name.clone(),
                kind: v.kind.clone(),
                own: false,
                used: v.used.map(crate::render::size).unwrap_or_default(),
                size: v.size.map(crate::render::size).unwrap_or_default(),
                mount: v.mountpoint.clone().unwrap_or_else(|| "-".into()),
                fs: v.fs.clone().unwrap_or_default(),
                actions: standalone_actions(v, system),
            })
            .collect();
        let mut facts = vec![crate::render::size(d.size)];
        if !d.model.is_empty() && d.model != "-" {
            facts.push(d.model.clone());
        }
        facts.push(if system {
            "this box's system disk".to_string()
        } else {
            "wipe it to make it a free disk".to_string()
        });
        home.disks.push(ArrayView {
            idx: usize::MAX,
            name: d.name.clone(),
            head: [state, facts.join(" · ")],
            vols,
            disks: vec![view],
            actions,
            ..Default::default()
        });
    }

    if !x.importable.is_empty() {
        home.global.push((
            'i',
            "Import a ZFS Pool".into(),
            Act::Sub(
                "Import which pool".into(),
                x.importable
                    .iter()
                    .map(|p| {
                        pick(
                            format!("Import {p}"),
                            vec![argv(&["zfs", "pool", "import", p])],
                        )
                    })
                    .collect(),
            ),
        ));
    }
    if !x.assemble.is_empty() {
        home.global.push(run(
            ' ',
            &format!(
                "Start md arrays from mdadm.conf ({})",
                x.assemble.join(", ")
            ),
            format!(
                "Start md arrays from mdadm.conf ({})",
                x.assemble.join(", ")
            ),
            vec![argv(&["mdadm", "assemble"])],
        ));
    }
    if x.locked > 0 {
        home.global.push(run(
            'l',
            &format!("Unlock LUKS volumes ({} locked)", x.locked),
            format!("Unlock LUKS volumes ({} locked)", x.locked),
            vec![argv(&["luks", "open", "--all"])],
        ));
    }
    home
}

/// A filesystem on a disk no array uses: unmount it (and drop its fstab line), or
/// mount it when it isn't. Nothing on the system disk.
fn standalone_actions(v: &Volume, system: bool) -> Vec<Item> {
    if system {
        return vec![];
    }
    let k = v.name.trim_start_matches("/dev/");
    match &v.mountpoint {
        Some(mp) if mp.starts_with('/') => vec![run(
            'u',
            "Unmount (files stay; drops its fstab line)",
            format!("Unmount {k} from {mp} (files stay; drops its fstab line)"),
            vec![argv(&["disk", "unmount", k])],
        )],
        _ if matches!(v.fs.as_deref(), Some("xfs" | "ext4" | "ext3" | "btrfs")) => vec![run(
            'm',
            "Mount (at the next /mnt/diskN, added to fstab)",
            format!("Mount {k} (at the next /mnt/diskN, added to fstab)"),
            vec![argv(&["disk", "mount", k])],
        )],
        _ => vec![],
    }
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::host::FixtureHost;
    use crate::safety::Machine;

    fn cmds(items: &[Item], key: char) -> Vec<Vec<String>> {
        match items.iter().find(|i| i.0 == key).map(|i| &i.2) {
            Some(Act::Run(_, c) | Act::Steps(_, c, _)) => c.clone(),
            Some(Act::Either(_, y, _)) => vec![y.cmd.clone()],
            other => panic!("no command on {key}: {other:?}"),
        }
    }

    fn keys(items: &[Item]) -> String {
        items.iter().map(|i| i.0).filter(|k| *k != ' ').collect()
    }

    pub fn mixed() -> (Inventory, Vec<DiskRow>, Extra) {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
        let host = FixtureHost::new(&dir);
        let m = Machine::read(&host);
        let disks = super::super::disk_rows(&m, &host);
        let snap = |vol: &str, name: &str, t: i64| crate::ops::snapshot::Snap {
            id: format!("{vol}@{name}"),
            volume: vol.into(),
            name: name.into(),
            created: Some(t),
            used: Some(1 << 20),
            managed: true,
            label: Some("daily".into()),
            base: false,
        };
        let x = Extra {
            unmounted: vec![(
                "/srv/old".into(),
                "/dev/md0".into(),
                "subvol=/@old,noatime".into(),
            )],
            scheds: vec![
                SchedView {
                    id: "snap-media".into(),
                    task: "snapshot".into(),
                    target: "tank/media".into(),
                    when: "daily".into(),
                    ..Default::default()
                },
                SchedView {
                    id: "sync".into(),
                    task: "snapraid-sync".into(),
                    target: String::new(),
                    when: "daily".into(),
                    ..Default::default()
                },
            ],
            snaps: vec![
                ("zfs", "tank".into(), vec![]),
                (
                    "zfs",
                    "tank/media".into(),
                    vec![snap("tank/media", "a", 1000), {
                        let mut b = snap("tank/media", "b", 2000);
                        b.base = true;
                        b
                    }],
                ),
                (
                    "btrfs",
                    "/backup".into(),
                    vec![{
                        let mut c = snap("/backup", "c", 1500);
                        c.base = true;
                        c
                    }],
                ),
            ],
            importable: vec!["old".into()],
            assemble: vec![],
            locked: 1,
            now: 3000,
            rebuilds: [("data".to_string(), "recovery 25.0%".to_string())].into(),
            timers: Default::default(),
            snap_totals: [("tank/media".to_string(), 3u64 << 20)].into(),
        };
        (m.inv, disks, x)
    }

    #[test]
    fn a_lone_filesystem_mounts_and_unmounts() {
        let mut v = Volume {
            name: "/dev/sdk1".into(),
            kind: "filesystem".into(),
            mountpoint: Some("/srv/media".into()),
            used: None,
            size: None,
            fs: Some("xfs".into()),
            note: None,
        };
        let a = standalone_actions(&v, false);
        assert_eq!(a.len(), 1);
        assert!(a[0].1 == "Unmount", "{:?}", a[0].1);
        assert!(matches!(&a[0].2, Act::Run(_, c) if c[0] == ["disk", "unmount", "sdk1"]));
        v.mountpoint = None;
        let a = standalone_actions(&v, false);
        assert!(matches!(&a[0].2, Act::Run(_, c) if c[0] == ["disk", "mount", "sdk1"]));
        assert!(
            standalone_actions(&v, true).is_empty(),
            "never on the system disk"
        );
    }

    #[test]
    fn home_of_the_mixed_box() {
        let (inv, disks, x) = mixed();
        let h = build(&inv, &disks, &x);
        let find = |n: &str| h.arrays.iter().find(|a| a.name == n).unwrap();
        let tank = find("tank");
        assert_eq!(tank.head[0], "ZFS raidz1");
        assert!(
            tank.head[1].starts_with("3 disks · 7.2T usable · 4.2T free · healthy"),
            "{}",
            tank.head[1]
        );
        assert_eq!(find("data").head[0], "md RAID 5 + Btrfs");
        assert!(find("data").head[1].contains("degraded"));
        assert_eq!(find("storage").head[0], "mergerfs + SnapRAID");
        assert!(find("storage").head[1].starts_with("3 data · 1 parity · "));
        assert_eq!(keys(&tank.actions), "Raed");
        assert_eq!(
            cmds(&tank.actions, 'd'),
            vec![argv(&["zfs", "pool", "destroy", "tank"])]
        );
        assert_eq!(
            cmds(&tank.actions, 'e'),
            vec![argv(&["zfs", "pool", "expand", "tank"])]
        );
        // Add a disk: the blank free disk sdf, attached.
        match &tank.actions.iter().find(|i| i.0 == 'a').unwrap().2 {
            Act::Sub(_, items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(
                    items[0].2,
                    Act::Run(
                        items[0].1.clone(),
                        vec![argv(&["zfs", "pool", "attach", "tank", "sdf"])]
                    )
                );
            }
            a => panic!("{a:?}"),
        }
        let vols: Vec<&str> = tank.vols.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            vols,
            ["tank", "media", "vm-disk"],
            "the pool's own dataset comes first"
        );
        assert!(tank.vols[0].own && !keys(&tank.vols[0].actions).contains('d'));
        assert_eq!(keys(&tank.vols[1].actions), "pucd");
        assert_eq!(
            tank.vols[1].actions[0].2,
            Act::Input(Input {
                what: "set properties of tank/media".into(),
                prompt: "PROP=VALUE ... (compression=zstd quota=1T recordsize=1M)".into(),
                init: String::new(),
                prefix: argv(&["zfs", "dataset", "set", "tank/media"]),
                suffix: vec![],
                mode: InputMode::Words,
            })
        );
        assert_eq!(keys(&tank.vols[2].actions), "zd");
        assert_eq!(
            cmds(&tank.vols[2].actions, 'd'),
            vec![argv(&["zfs", "volume", "destroy", "tank/vm-disk"])]
        );
        assert_eq!(tank.disks.len(), 3);
        assert_eq!(
            cmds(&tank.disks[0].actions, 'o'),
            vec![argv(&["disk", "offline", "tank", "sda"])]
        );
        // Replace: a menu of the blank disks big enough.
        match tank.disks[0]
            .actions
            .iter()
            .find(|i| i.0 == 'r')
            .map(|i| &i.2)
        {
            Some(Act::Sub(title, items)) => {
                assert_eq!(title, "Replace sda with which disk");
                let all: Vec<Vec<String>> = items
                    .iter()
                    .flat_map(|i| match &i.2 {
                        Act::Run(_, c) => c.clone(),
                        _ => vec![],
                    })
                    .collect();
                assert!(!all.is_empty());
                assert!(
                    all.iter()
                        .all(|c| c[..3] == argv(&["replace", "tank", "sda"]))
                );
            }
            other => panic!("{other:?}"),
        }
        // Snapshots: one heading per dataset, newest snapshot first.
        let names: Vec<&str> = tank.snaps.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["tank", "tank/media", "b", "a"]);
        assert_eq!(keys(&tank.snaps[1].actions), "cp");
        assert_eq!(tank.snaps[2].when, "16 minutes ago");
        assert_eq!(
            cmds(&tank.snaps[2].actions, 'b'),
            vec![argv(&["snapshot", "rollback", "zfs", "tank/media@b"])]
        );
        // An older one: destroys the newer ones, each asked about on its own.
        assert_eq!(
            cmds(&tank.snaps[3].actions, 'b'),
            vec![argv(&[
                "snapshot",
                "rollback",
                "zfs",
                "tank/media@a",
                "--destroy-newer"
            ])]
        );
        match &tank.snaps[3].actions.iter().find(|i| i.0 == 'b').unwrap().2 {
            Act::Steps(what, _, asks) => {
                assert_eq!(what, "Snapshot Rollback");
                assert_eq!(asks.len(), 2);
                assert_eq!(asks[1], "Destroy b snapshot?");
                assert_eq!(asks[0], "Destroy data since b snapshot?");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(tank.scheds[0].id, "snap-media");
        // md: degraded data array, sde is faulty: remove it; the others: mark failed.
        let data = find("data");
        assert_eq!(cmds(&data.actions, 'r'), vec![argv(&["repair", "data"])]);
        assert!(data.head[1].contains("recovery 25.0%"), "{}", data.head[1]);
        assert!(!keys(&tank.actions).contains('r'));
        let sde = data.disks.iter().find(|d| d.name == "sde").unwrap();
        assert_eq!(keys(&sde.actions), "dr");
        let sdd = data.disks.iter().find(|d| d.name == "sdd").unwrap();
        assert_eq!(keys(&sdd.actions), "or");
        assert_eq!(
            cmds(
                &data.vols.iter().find(|v| v.name == "@old").unwrap().actions,
                'd'
            ),
            vec![argv(&["btrfs", "subvolume", "delete", "data", "@old"])]
        );
        // Unmount / Mount on every kind, not only ZFS: @data is
        // mounted; @old was unmounted by bp, so Mount puts it back where it was.
        let vol = |n: &str| &data.vols.iter().find(|v| v.name == n).unwrap().actions;
        assert_eq!(
            cmds(vol("@data"), 'u'),
            vec![argv(&["volume", "unmount", "/srv/data"])]
        );
        // Mount asks where, the old path filled in (Enter keeps it).
        match &vol("@old").iter().find(|i| i.0 == 'm').unwrap().2 {
            Act::Input(i) => {
                assert_eq!(i.init, "/srv/old");
                assert_eq!(
                    i.command("/srv/old").unwrap(),
                    argv(&["volume", "mount", "/srv/old", "--at", "/srv/old"])
                );
            }
            other => panic!("{other:?}"),
        }
        // Change Mount on a mounted one: bp volume move OLD NEW.
        match &vol("@data").iter().find(|i| i.0 == 'c').unwrap().2 {
            Act::Input(i) => assert_eq!(
                i.command("/srv/d2").unwrap(),
                argv(&["volume", "move", "/srv/data", "/srv/d2"])
            ),
            other => panic!("{other:?}"),
        }
        assert!(
            vol("@old").iter().filter(|i| i.0 == 'm').count() == 1,
            "no second Mount asking for a path"
        );
        // The system's VG: no destroy, nor of its root and swap LVs.
        let vg0 = find("vg0");
        assert!(vg0.head[1].contains("this box's system") && !keys(&vg0.actions).contains('d'));
        assert!(vg0.vols.iter().all(|v| !keys(&v.actions).contains('d')));
        // Btrfs backup: its snapshots; remove/replace per device.
        let backup = find("backup");
        assert_eq!(backup.snaps.len(), 2);
        assert_eq!(keys(&backup.disks[0].actions), "dr");
        // mergerfs + SnapRAID: destroy both; take a data disk out of the pool.
        let st = find("storage");
        // The mergerfs pool's mount is its volume.
        assert_eq!(st.vols.len(), 1);
        assert_eq!(st.vols[0].mount, "/mnt/storage");
        assert_eq!(
            cmds(&st.actions, 'd'),
            vec![
                argv(&["snapraid", "destroy"]),
                argv(&["mergerfs", "destroy", "/mnt/storage"])
            ]
        );
        assert_eq!(
            cmds(&st.disks[0].actions, 'd'),
            vec![argv(&[
                "mergerfs",
                "branch",
                "remove",
                "/mnt/storage",
                "/mnt/disk1"
            ])]
        );
        assert!(
            st.disks
                .iter()
                .find(|d| d.state == "parity")
                .unwrap()
                .actions
                .is_empty()
        );
        // Free disks: only the blank sdf (format, add, zero); sdg holds something, so
        // it is its own choice (wipe, zero) until wiped.
        let free: Vec<&str> = h.free.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(free, ["sdf"]);
        assert_eq!(keys(&h.free[0].actions), "faz");
        let sdg = &h.disks[0];
        assert_eq!(sdg.name, "sdg");
        assert_eq!(keys(&sdg.actions), "dz");
        assert_eq!(sdg.disks.len(), 1);
        assert!(sdg.head[1].contains("wipe it to make it a free disk"));
        assert_eq!(
            cmds(&sdg.actions, 'z'),
            vec![argv(&["disk", "wipe", "sdg", "--zero"])]
        );
        // Global: import, unlock.
        assert_eq!(keys(&h.global), "il");
    }

    #[test]
    fn input_commands() {
        let i = Input {
            what: String::new(),
            prompt: String::new(),
            init: String::new(),
            prefix: argv(&["snapshot", "prune", "zfs", "tank"]),
            suffix: vec![],
            mode: InputMode::Keep,
        };
        assert_eq!(
            i.command("24h 7d").unwrap(),
            argv(&[
                "snapshot",
                "prune",
                "zfs",
                "tank",
                "--keep-hourly",
                "24",
                "--keep-daily",
                "7"
            ])
        );
        assert!(i.command("7x").is_err());
        assert!(i.command("  ").is_err());
    }
}
