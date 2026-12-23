//! `bp configure`: a full-screen guided setup (Ratatui), shaped like the disk screen of
//! an OS installer. Disks, then layout, name, volumes and mounts, schedules, then a
//! review of the plan as the same commented script `bp config script` writes. Running
//! it runs those `bp` commands one after another in a window on the screen (see
//! `runner.rs`), each with its own checks. Nothing changes on the box before that.
//!
//! The screens are plain state (this file) plus draw functions (`ui.rs`), so they can be
//! tested by rendering into a buffer.

mod grid;
mod runner;
mod tree;
mod ui;

pub use grid::{Col, Grid, Src};
pub use tree::{Act, ArrayView, DiskView, Home, Item, SchedView, SnapRow};

use std::io::IsTerminal;

use clap::Args;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::Ctx;
use super::script::{Block, Line};
use crate::render::size;
use crate::safety::{self, Machine};

#[derive(Args)]
pub struct ConfigureArgs {
    /// Save the plan as a script to this file instead of running it (the review
    /// step's save then defaults to it)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<String>,
}

/// One disk on the first screen.
#[derive(Debug, Clone)]
pub struct DiskRow {
    pub name: String,
    /// What goes into the commands: the by-id path when there is one.
    pub path: String,
    pub size: u64,
    pub kind: String,
    pub model: String,
    pub serial: String,
    /// Why it can't be picked (system disk, in an array, holds something).
    pub why: Option<String>,
    /// A data disk with one filesystem (xfs, ext4, btrfs) that can be pooled as it is,
    /// keeping its files: the filesystem, and where it is mounted now.
    pub keep: Option<String>,
    pub mounted: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// ZFS pool; level is the vdev word (`mirror`, `raidz1`) or "" for one disk.
    Zfs,
    /// md array with LVM on top (XFS/ext4 volumes).
    MdLvm,
    /// md array with Btrfs on top.
    MdBtrfs,
    /// Btrfs on the disks itself; level is the data profile.
    Btrfs,
    /// One disk, one filesystem (`bp disk format`); level is the filesystem.
    Single,
    /// mergerfs pool over formatted disks with SnapRAID parity; level is the number of
    /// parity disks (the largest ones).
    Pooled,
    /// An md array without anything bp adds volumes to (existing arrays only).
    Md,
}

/// An array this box has, to add volumes or schedules to.
#[derive(Debug, Clone)]
pub struct Existing {
    pub name: String,
    pub kind: Kind,
    pub label: String,
    /// ZFS pool root or Btrfs top mount ("" if none).
    pub mount: String,
    /// Volume names it has (datasets without the pool prefix, subvolumes, LVs).
    pub vols: Vec<String>,
}

impl Existing {
    /// Whether bp can add volumes to it (else only schedules).
    pub fn takes_volumes(&self) -> bool {
        matches!(
            self.kind,
            Kind::Zfs | Kind::Btrfs | Kind::MdBtrfs | Kind::MdLvm
        )
    }
}

/// Encryption choices on the Details screen.
pub const ENC: [&str; 4] = [
    "none",
    "LUKS, key file: unlocks at boot",
    "LUKS, key file with a passphrase: bp luks open after boot",
    "LUKS, passphrase only: bp luks open after boot",
];

#[derive(Debug, Clone)]
pub struct Layout {
    pub kind: Kind,
    pub level: &'static str,
    pub label: String,
    /// Programs this box lacks for it: shown dimmed with what to install, and not
    /// pickable (don't offer what bp then refuses).
    pub needs: Vec<&'static str>,
    /// Another reason it can't be picked now (too few disks, a picked disk keeps its
    /// files): shown dimmed with this, like a missing tool.
    pub why: String,
    pub usable: u64,
    /// How many disks can fail without losing data.
    pub fail: usize,
    pub about: &'static str,
}

impl Layout {
    /// Whether it can be picked now.
    pub fn ok(&self) -> bool {
        self.needs.is_empty() && self.why.is_empty()
    }

    /// Why it can't be picked (empty when it can).
    pub fn reason(&self, family: crate::doctor::Family) -> String {
        if !self.why.is_empty() {
            self.why.clone()
        } else if !self.needs.is_empty() {
            crate::doctor::needs(family, &self.needs)
        } else {
            String::new()
        }
    }
}

/// The layouts that fit `sizes` (the picked disks), for the tools this box has. The
/// common ones that need more disks than picked are listed too, dimmed, with how many.
pub fn layouts(sizes: &[u64], has: &dyn Fn(&str) -> bool) -> Vec<Layout> {
    let n = sizes.len();
    let min = sizes.iter().copied().min().unwrap_or(0);
    let total: u64 = sizes.iter().sum();
    let max = sizes.iter().copied().max().unwrap_or(0);
    let mut out = vec![];
    // The programs the layouts being added need and this box lacks.
    let need = std::cell::RefCell::new(Vec::<&'static str>::new());
    let miss = |ps: &[&'static str]| -> Vec<&'static str> {
        ps.iter().copied().filter(|p| !has(p)).collect()
    };
    let mut add = |kind, level, label: &str, usable, fail, about| {
        out.push(Layout {
            kind,
            level,
            label: label.to_string(),
            needs: need.borrow().clone(),
            why: String::new(),
            usable,
            fail,
            about,
        })
    };
    let n64 = n as u64;
    {
        *need.borrow_mut() = miss(&["zpool"]);
        if n == 1 {
            add(
                Kind::Zfs,
                "",
                "ZFS, one disk",
                min,
                0,
                "checksums and snapshots, no redundancy",
            );
        }
        if n >= 2 {
            add(
                Kind::Zfs,
                "mirror",
                "ZFS mirror",
                min,
                n - 1,
                "every disk a full copy; fast, simple",
            );
        }
        if n >= 3 {
            add(
                Kind::Zfs,
                "raidz1",
                "ZFS raidz1",
                min * (n64 - 1),
                1,
                "one disk of parity; good for 3-5 disks",
            );
        }
        if n >= 4 {
            add(
                Kind::Zfs,
                "raidz2",
                "ZFS raidz2",
                min * (n64 - 2),
                2,
                "two disks of parity; big disks, 4+",
            );
        }
        if n >= 5 {
            add(
                Kind::Zfs,
                "raidz3",
                "ZFS raidz3",
                min * (n64 - 3),
                3,
                "three disks of parity; many big disks",
            );
        }
    }
    {
        *need.borrow_mut() = miss(&["mkfs.btrfs"]);
        if n == 1 {
            add(
                Kind::Btrfs,
                "single",
                "Btrfs, one disk",
                min,
                0,
                "checksums and snapshots, no redundancy",
            );
        }
        if n >= 2 {
            // raid1 keeps two copies on different disks; mixed sizes work.
            add(
                Kind::Btrfs,
                "raid1",
                "Btrfs raid1",
                (total / 2).min(total - max),
                1,
                "two copies of everything; mixed sizes are fine",
            );
        }
        if n >= 4 {
            add(
                Kind::Btrfs,
                "raid10",
                "Btrfs raid10",
                total / 2,
                1,
                "two copies, striped; faster raid1",
            );
        }
    }
    {
        let md: Vec<(&'static str, &str, u64, usize, &'static str)> = [
            (
                "1",
                "RAID 1",
                2,
                min,
                n.saturating_sub(1),
                "every disk a full copy",
            ),
            (
                "5",
                "RAID 5",
                3,
                min * n64.saturating_sub(1),
                1,
                "one disk of parity",
            ),
            (
                "6",
                "RAID 6",
                4,
                min * n64.saturating_sub(2),
                2,
                "two disks of parity",
            ),
            (
                "10",
                "RAID 10",
                4,
                min * n64 / 2,
                1,
                "mirrored pairs, striped",
            ),
        ]
        .into_iter()
        .filter(|(l, _, need, ..)| n >= *need && (*l != "10" || n % 2 == 0))
        .map(|(l, name, _, u, f, a)| (l, name, u, f, a))
        .collect();
        for (level, name, usable, fail, about) in md {
            {
                *need.borrow_mut() = miss(&["mdadm", "vgcreate"]);
                add(
                    Kind::MdLvm,
                    level,
                    &format!("md {name} + LVM"),
                    usable,
                    fail,
                    about,
                );
            }
            {
                *need.borrow_mut() = miss(&["mdadm", "mkfs.btrfs"]);
                add(
                    Kind::MdBtrfs,
                    level,
                    &format!("md {name} + Btrfs"),
                    usable,
                    fail,
                    about,
                );
            }
        }
    }
    if n >= 2 {
        *need.borrow_mut() = miss(&["mergerfs", "snapraid"]);
        let mut big = sizes.to_vec();
        big.sort_unstable_by(|a, b| b.cmp(a));
        add(
            Kind::Pooled,
            "1",
            "mergerfs + SnapRAID",
            total - big[0],
            1,
            "mixed sizes, files stay on plain disks; parity on the largest, synced nightly",
        );
        if n >= 4 {
            add(
                Kind::Pooled,
                "2",
                "mergerfs + SnapRAID, 2 parity",
                total - big[0] - big[1],
                2,
                "as above, parity on the two largest disks",
            );
        }
    }
    if n == 1 {
        *need.borrow_mut() = miss(&["mkfs.xfs"]);
        {
            add(
                Kind::Single,
                "xfs",
                "XFS on one disk",
                min,
                0,
                "plain filesystem, no redundancy",
            );
        }
        *need.borrow_mut() = miss(&["mkfs.ext4"]);
        {
            add(
                Kind::Single,
                "ext4",
                "ext4 on one disk",
                min,
                0,
                "plain filesystem, no redundancy",
            );
        }
    }
    // The common layouts that need more disks: shown dimmed, so it's clear why they
    // aren't offered.
    let more: [(usize, Kind, &'static str, &str, &[&'static str]); 5] = [
        (2, Kind::Zfs, "mirror", "ZFS mirror", &["zpool"]),
        (3, Kind::Zfs, "raidz1", "ZFS raidz1", &["zpool"]),
        (2, Kind::Btrfs, "raid1", "Btrfs raid1", &["mkfs.btrfs"]),
        (
            3,
            Kind::MdLvm,
            "5",
            "md RAID 5 + LVM",
            &["mdadm", "vgcreate"],
        ),
        (
            2,
            Kind::Pooled,
            "1",
            "mergerfs + SnapRAID",
            &["mergerfs", "snapraid"],
        ),
    ];
    for (k, kind, level, label, tools) in more {
        if n < k {
            out.push(Layout {
                kind,
                level,
                label: label.to_string(),
                needs: miss(tools),
                why: format!("needs {k}+ disks ({n} picked): tick more with Space"),
                usable: 0,
                fail: 0,
                about: "",
            });
        }
    }
    // What this box can make first; the rest after, dimmed.
    out.sort_by_key(|l| !l.ok());
    out
}

/// A volume on the volumes screen: dataset, subvolume or LV.
#[derive(Debug, Clone, PartialEq)]
pub struct Vol {
    pub name: String,
    /// Empty: not mounted on its own (ZFS: inherits the pool's path).
    pub mount: String,
    /// LVs only: `100G`, `100%FREE`.
    pub size: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sched {
    pub on: bool,
    pub id: String,
    pub task: &'static str,
    /// The array (scrub, check), dataset or mount point (snapshot), "" (SnapRAID).
    pub target: String,
    pub when: String,
    /// snapshot retention, e.g. `24h 7d 4w 6m` (hourly, daily, weekly, monthly).
    pub keep: String,
    pub about: String,
}

/// Schedules screen columns: tick, task, target, when, keep.
pub const SCHED_COLS: usize = 5;

/// What a task does, for the WHAT column.
pub fn task_about(task: &str) -> &'static str {
    match task {
        "snapraid-sync" => "update parity",
        "snapraid-scrub" => "sync, then check part of the array",
        "scrub" => "read every block, repair from redundancy",
        "check" => "health: disks, errors, free space",
        "snapshot" => "snapshots, pruned to KEEP",
        _ => "",
    }
}

/// Parse `24h 7d 4w 6m` into (hourly, daily, weekly, monthly).
pub fn parse_keep(k: &str) -> Result<[usize; 4], String> {
    let mut out = [0usize; 4];
    for w in k.split_whitespace() {
        let (n, unit) = w.split_at(w.len().saturating_sub(1));
        let i = match unit {
            "h" => 0,
            "d" => 1,
            "w" => 2,
            "m" => 3,
            _ => {
                return Err(format!(
                    "keep {w:?}: use a number and h, d, w or m (24h 7d 4w 6m)"
                ));
            }
        };
        out[i] = n
            .parse()
            .map_err(|_| format!("keep {w:?}: use a number and h, d, w or m (24h 7d 4w 6m)"))?;
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// New array, or add to one this box has (only when it has arrays).
    Start,
    Disks,
    Layout,
    Details,
    Volumes,
    Schedules,
    Review,
}

pub struct App {
    pub step: Step,
    pub disks: Vec<DiskRow>,
    pub picked: Vec<bool>,
    pub cursor: usize,
    pub layouts: Vec<Layout>,
    pub layout: usize,
    /// Details: array name, the array's own mount point (ZFS pool root, Btrfs top,
    /// single disk), LVM filesystem.
    pub name: String,
    pub mount: String,
    pub fs: &'static str,
    /// Which Details field has focus (0 name, 1 mount, 2 fs).
    pub field: usize,
    pub vols: Vec<Vol>,
    /// Volumes screen: column with focus.
    pub col: usize,
    pub scheds: Vec<Sched>,
    /// Review: scroll offset.
    pub scroll: u16,
    /// A line shown above the help line (error or result).
    pub message: Option<String>,
    /// Review: typing a file name to save to.
    pub saving: Option<String>,
    pub dry_run: bool,
    pub output: Option<String>,
    /// Commands already run (after a failure, running again goes on from here).
    pub ran: usize,
    /// Mount points in use on this box (mounted or in fstab).
    pub taken: Vec<String>,
    pub names: Vec<String>,
    /// Encryption choice, an index into `ENC`.
    pub enc: usize,
    /// For install hints on layouts whose tools are missing.
    pub family: crate::doctor::Family,
    /// Key names in bp's key store.
    pub keys: Vec<String>,
    /// Arrays on this box (the start screen) and the one being added to.
    pub arrays: Vec<Existing>,
    pub existing: Option<Existing>,
    /// Schedules this box has: ids, and (task, target) pairs.
    pub sched_ids: Vec<String>,
    pub sched_have: Vec<(String, String)>,
    /// The start screen's content (no arrays in it: built from `arrays`).
    pub home: Home,
    /// The main screen: focused row and column, the first row shown (kept between
    /// draws so the table scrolls only when the focus leaves it), which list is open.
    pub row: usize,
    pub gcol: Col,
    pub top: std::cell::Cell<usize>,
    pub screen: Screen,
    /// Cells new since the last read (marked until the focus moves): `d:sdf`,
    /// `v:tank/photos`, `b:tank`.
    pub fresh: Vec<String>,
    /// What ran this session, oldest first (the log, `l`), and the one shown in the
    /// output window; `watch` shows the running one.
    pub runs: Vec<runner::Job>,
    pub viewing: Option<usize>,
    pub watch: bool,
    /// The job started next is one to watch to its end (Show Output): its window
    /// stays open after it ends.
    pub show_job: bool,
    /// Job states read again in the background (`bp schedule ls`), and when last.
    pub job_poll: Option<std::sync::mpsc::Receiver<JobStates>>,
    pub job_polled: Option<std::time::Instant>,
    /// Btrfs snapshot sizes to measure (a target), and the measuring in the background.
    pub want_sizes: Option<String>,
    pub sizes: Option<std::sync::mpsc::Receiver<Sizes>>,
    /// Start screen: bp commands to check (dry run) before asking.
    pub want: Option<(String, Vec<Vec<String>>)>,
    /// The questions for the window `want` opens (Act::Steps).
    pub want_asks: Vec<String>,
    /// Its title: the menu entry picked ("Wipe").
    pub want_title: String,
    /// Act::Either: Enter alone is yes, and no opens this command and question.
    pub want_no: Option<tree::Branch>,
    /// The confirm window is for the new-array plan from the review (its run then
    /// goes back to the review on a failure).
    pub wizard_confirm: bool,
    /// The confirmation window: what the commands would do, waiting for y or a name.
    pub confirm: Option<runner::Confirm>,
    /// Commands running (or just done) in the output window, and whether they are the
    /// new-array plan (the review) rather than a start-screen action.
    pub job: Option<runner::Job>,
    pub wizard_job: bool,
    /// Start screen: the open action menu (title, entries) and its selection.
    pub menu: Option<(String, Vec<Item>, usize)>,
    /// Start screen: a line being typed for an action (a size, properties).
    pub input: Option<(tree::Input, String)>,
}

pub enum Outcome {
    Quit,
    Run,
    Save(String),
    /// Run these bp commands (confirmed) in the output window, without leaving.
    Start(String, Vec<Vec<String>>),
    /// Leave the screen, run these bp commands on the terminal (they ask for a
    /// passphrase themselves), then come back to the start screen.
    Exec(Vec<Vec<String>>),
}

/// Job id -> its state now.
pub type JobStates = std::collections::HashMap<String, super::schedule::JobState>;

/// Measured snapshot sizes: the target, and (snapshot name, bytes).
pub type Sizes = (String, Vec<(String, u64)>);

/// The main screen, or a list opened from it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Screen {
    Main,
    /// A volume's snapshots: block, volume row, selected snapshot.
    Snaps {
        blk: usize,
        vol: usize,
        sel: usize,
    },
    /// Jobs: those covering one volume (block, volume row), or all; selected row.
    Jobs {
        filter: Option<(usize, usize)>,
        sel: usize,
    },
    /// What ran this session, newest first.
    Log {
        sel: usize,
    },
}

impl App {
    pub fn new(disks: Vec<DiskRow>) -> App {
        App {
            step: Step::Disks,
            picked: vec![false; disks.len()],
            disks,
            cursor: 0,
            layouts: vec![],
            layout: 0,
            name: String::new(),
            mount: String::new(),
            fs: "xfs",
            field: 0,
            vols: vec![],
            col: 0,
            scheds: vec![],
            scroll: 0,
            message: None,
            saving: None,
            dry_run: false,
            output: None,
            ran: 0,
            taken: vec![],
            names: vec![],
            enc: 0,
            family: crate::doctor::Family::Debian,
            keys: vec![],
            arrays: vec![],
            existing: None,
            sched_ids: vec![],
            sched_have: vec![],
            home: Home::default(),
            row: 0,
            gcol: Col::Array,
            top: std::cell::Cell::new(0),
            screen: Screen::Main,
            fresh: vec![],
            runs: vec![],
            viewing: None,
            watch: false,
            show_job: false,
            job_poll: None,
            job_polled: None,
            want_sizes: None,
            sizes: None,
            want: None,
            want_asks: vec![],
            want_title: String::new(),
            want_no: None,
            wizard_confirm: false,
            confirm: None,
            job: None,
            wizard_job: false,
            menu: None,
            input: None,
        }
    }

    pub fn picked_disks(&self) -> Vec<&DiskRow> {
        self.disks
            .iter()
            .zip(&self.picked)
            .filter(|(_, p)| **p)
            .map(|(d, _)| d)
            .collect()
    }

    pub fn current(&self) -> Option<&Layout> {
        self.layouts.get(self.layout)
    }

    pub fn kind(&self) -> Kind {
        if let Some(e) = &self.existing {
            return e.kind;
        }
        self.current().map(|l| l.kind).unwrap_or(Kind::Single)
    }

    /// Whether the volumes screen has a size column (LVs).
    pub fn sized(&self) -> bool {
        self.kind() == Kind::MdLvm
    }

    /// Whether Details asks for the array's own mount point.
    pub fn has_mount(&self) -> bool {
        matches!(
            self.kind(),
            Kind::Zfs | Kind::Btrfs | Kind::MdBtrfs | Kind::Single | Kind::Pooled
        )
    }

    /// Whether the Details screen offers encryption for this layout.
    pub fn can_encrypt(&self) -> bool {
        self.existing.is_none()
            && matches!(
                self.kind(),
                Kind::Zfs | Kind::Btrfs | Kind::MdLvm | Kind::MdBtrfs
            )
    }

    /// Fields on the Details screen: name, mount (or LVM filesystem), encryption.
    pub fn fields(&self) -> usize {
        if self.can_encrypt() { 3 } else { 2 }
    }

    /// Whether the layout has no volumes step (one filesystem, or a pool of disks).
    fn no_volumes(&self) -> bool {
        match &self.existing {
            Some(e) => !e.takes_volumes(),
            None => matches!(self.kind(), Kind::Single | Kind::Pooled),
        }
    }

    /// SnapRAID layout: (parity disks, data disks), parity on the largest.
    pub fn pooled_roles(&self) -> (Vec<&DiskRow>, Vec<&DiskRow>) {
        let p: usize = self
            .current()
            .and_then(|l| l.level.parse().ok())
            .unwrap_or(1);
        let mut d = self.picked_disks();
        d.sort_by_key(|x| std::cmp::Reverse(x.size));
        // Parity on empty disks when they are big enough (a disk that keeps its files
        // would need room for the parity file next to them), else the largest.
        let blank: Vec<&DiskRow> = d
            .iter()
            .filter(|x| x.keep.is_none())
            .copied()
            .take(p)
            .collect();
        if blank.len() == p {
            let biggest_data = d
                .iter()
                .filter(|x| !blank.iter().any(|b| b.name == x.name))
                .map(|x| x.size)
                .max()
                .unwrap_or(0);
            if blank.iter().all(|b| b.size >= biggest_data) {
                let data = d
                    .into_iter()
                    .filter(|x| !blank.iter().any(|b| b.name == x.name))
                    .collect();
                return (blank, data);
            }
        }
        let data = d.split_off(p.min(d.len()));
        (d, data)
    }

    /// The next free `/mnt/PREFIXN` paths, `count` of them.
    fn free_mounts(&self, prefix: &str, count: usize, skip: &[String]) -> Vec<String> {
        let mut out = vec![];
        let mut i = 1;
        while out.len() < count {
            let p = format!("/mnt/{prefix}{i}");
            if !self.taken.contains(&p) && !skip.contains(&p) {
                out.push(p);
            }
            i += 1;
        }
        out
    }

    fn start(&mut self) {
        self.existing = None;
        self.step = Step::Start;
        self.cursor = 0;
        self.message = None;
    }

    fn enter_layout(&mut self, has: &dyn Fn(&str) -> bool) {
        let sizes: Vec<u64> = self.picked_disks().iter().map(|d| d.size).collect();
        self.layouts = layouts(&sizes, has);
        // Disks that keep their files can only be pooled; every other layout erases
        // them: still listed, dimmed, saying which disk and what to do.
        let kept: Vec<String> = self
            .picked_disks()
            .iter()
            .filter(|d| d.keep.is_some())
            .map(|d| d.name.clone())
            .collect();
        if !kept.is_empty() {
            for l in &mut self.layouts {
                if l.kind != Kind::Pooled && l.why.is_empty() {
                    l.why = format!(
                        "would erase the files on {}: only mergerfs + SnapRAID keeps them; untick it, or wipe it first",
                        kept.join(", ")
                    );
                }
            }
            self.layouts.sort_by_key(|l| !l.ok());
        }
        self.layout = 0;
        self.step = Step::Layout;
    }

    fn enter_details(&mut self) {
        let base = match self.kind() {
            Kind::Zfs => "tank",
            Kind::Single => "disk",
            Kind::Pooled => "storage",
            _ => "data",
        };
        self.enc = 0;
        let mut name = base.to_string();
        let mut i = 1;
        while self.names.contains(&name) {
            i += 1;
            name = format!("{base}{i}");
        }
        self.name = name;
        self.mount = format!("/srv/{}", self.name);
        self.field = 0;
        self.step = Step::Details;
    }

    fn enter_volumes(&mut self) {
        let v = if self.existing.is_some() {
            vec![]
        } else {
            match self.kind() {
                Kind::MdLvm => vec![Vol {
                    name: "data".into(),
                    mount: format!("/srv/{}", self.name),
                    size: "100%FREE".into(),
                }],
                Kind::Single | Kind::Pooled | Kind::Md => vec![],
                _ => vec![Vol {
                    name: "data".into(),
                    mount: String::new(),
                    size: String::new(),
                }],
            }
        };
        self.vols = v;
        self.cursor = 0;
        self.col = 0;
        self.step = Step::Volumes;
    }

    fn enter_schedules(&mut self) {
        let n = self.name.clone();
        let kind = self.kind();
        let mut s = vec![];
        let snap_target = self.snapshot_target();
        let mut add = |id: String, task: &'static str, when: &str, about: &str| {
            let target = match task {
                "snapshot" => snap_target.clone(),
                "snapraid-sync" | "snapraid-scrub" => String::new(),
                _ => n.clone(),
            };
            s.push(Sched {
                on: true,
                id,
                task,
                target,
                when: when.into(),
                keep: if task == "snapshot" {
                    "7d".into()
                } else {
                    String::new()
                },
                about: about.into(),
            })
        };
        if kind == Kind::Pooled {
            add(
                format!("sync-{n}"),
                "snapraid-sync",
                "*-*-* 03:00",
                "update parity every night",
            );
            add(
                format!("scrub-{n}"),
                "snapraid-scrub",
                "Sun 05:00",
                "sync, then check part of the array",
            );
        } else if kind != Kind::Single && !(self.existing.is_some() && kind == Kind::MdLvm) {
            add(
                format!("scrub-{n}"),
                "scrub",
                "monthly",
                "read every block, repair from redundancy",
            );
        }
        add(
            format!("check-{n}"),
            "check",
            "daily",
            "health: disks, errors, free space",
        );
        if matches!(kind, Kind::Zfs | Kind::Btrfs | Kind::MdBtrfs)
            && !self.snapshot_target().is_empty()
        {
            add(
                format!("snap-{n}"),
                "snapshot",
                "daily",
                task_about("snapshot"),
            );
        }
        // Leave out what this box already runs.
        s.retain(|x| {
            let target = &x.target;
            !self.sched_ids.contains(&x.id)
                && !self.sched_have.iter().any(|(t, g)| {
                    t == x.task && (g == target || g == "all" || g.is_empty() && target.is_empty())
                })
        });
        // Adding volumes: snapshots of each new one, unless the pool's recursive
        // snapshots (ZFS) already take it along. LVM has no snapshots in bp.
        if self.existing.is_some() {
            let pool_snaps = self
                .sched_have
                .iter()
                .any(|(t, g)| t == "snapshot" && g == &n)
                || s.iter().any(|x| x.task == "snapshot" && x.target == n);
            for v in self.vols.iter().filter(|v| !v.name.is_empty()) {
                let target = match kind {
                    Kind::Zfs if !pool_snaps => format!("{n}/{}", v.name),
                    // bp snapshots a Btrfs subvolume by its own mount point.
                    Kind::Btrfs | Kind::MdBtrfs if !v.mount.is_empty() => v.mount.clone(),
                    _ => continue,
                };
                let mut id = format!("snap-{}", v.name.replace('/', "-"));
                let mut i = 2;
                while self.sched_ids.contains(&id) || s.iter().any(|x| x.id == id) {
                    id = format!("snap-{}-{i}", v.name.replace('/', "-"));
                    i += 1;
                }
                s.push(Sched {
                    on: true,
                    id,
                    task: "snapshot",
                    target,
                    when: "daily".into(),
                    keep: "7d".into(),
                    about: "snapshots of the new volume".into(),
                });
            }
        }
        self.scheds = s;
        self.cursor = 0;
        self.col = 0;
        self.step = Step::Schedules;
    }

    /// The target a schedule of this task gets ("" for SnapRAID tasks: one config).
    fn sched_target(&self, task: &str) -> String {
        match task {
            "snapshot" => self.snapshot_target(),
            "snapraid-sync" | "snapraid-scrub" => String::new(),
            _ => self.name.clone(),
        }
    }

    /// What a snapshot schedule works on: the pool (ZFS) or the top mount (Btrfs).
    fn snapshot_target(&self) -> String {
        match self.kind() {
            Kind::Zfs => self.name.clone(),
            _ => self.mount.clone(),
        }
    }

    /// Check Details and Volumes before going on; the message says what to fix.
    fn check_details(&self) -> Result<(), String> {
        let n = &self.name;
        if n.is_empty()
            || !n
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        {
            return Err("the name takes letters, digits, - _ and . only".into());
        }
        if self.names.contains(n) {
            return Err(format!("{n} already exists on this box"));
        }
        if self.has_mount() {
            self.check_mount(&self.mount, true)?;
        }
        Ok(())
    }

    fn check_mount(&self, p: &str, required: bool) -> Result<(), String> {
        if p.is_empty() {
            return if required {
                Err("give a mount point".into())
            } else {
                Ok(())
            };
        }
        super::check_mountpoint(p)?;
        if self
            .taken
            .iter()
            .any(|t| t.trim_end_matches('/') == p.trim_end_matches('/'))
        {
            return Err(format!(
                "{p} is already in use on this box (mounted or in /etc/fstab)"
            ));
        }
        Ok(())
    }

    fn check_volumes(&self) -> Result<(), String> {
        let mut seen: Vec<&str> = vec![];
        let mut mounts: Vec<&str> = vec![&self.mount];
        for v in &self.vols {
            if v.name.is_empty()
                || !v
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            {
                return Err("volume names take letters, digits, - _ and . only".into());
            }
            if self
                .existing
                .as_ref()
                .is_some_and(|e| e.vols.contains(&v.name))
            {
                return Err(format!("{} already has a volume {}", self.name, v.name));
            }
            if seen.contains(&v.name.as_str()) {
                return Err(format!("two volumes are called {}", v.name));
            }
            seen.push(&v.name);
            if self.sized() && v.size.is_empty() {
                return Err(format!(
                    "give {} a size (100G, 2T, 50%VG, 100%FREE)",
                    v.name
                ));
            }
            self.check_mount(&v.mount, false)?;
            if !v.mount.is_empty() {
                if mounts.contains(&v.mount.as_str()) {
                    return Err(format!("{} is used twice", v.mount));
                }
                mounts.push(&v.mount);
            }
        }
        Ok(())
    }

    /// The plan: one block for the array, as `bp config script` writes it.
    pub fn blocks(&self) -> Vec<Block> {
        let Some(l) = self.current() else {
            return vec![];
        };
        let n = self.name.as_str();
        let a = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let mut b = match &self.existing {
            Some(e) => Block::new(format!("Add to {} ({})", e.name, e.label)),
            None => Block::new(format!(
                "{} {n} ({} disks)",
                l.label,
                self.picked.iter().filter(|p| **p).count()
            )),
        };
        if self.existing.is_none() {
            self.create(&mut b, l);
        }
        let top = n.to_string();
        for v in &self.vols {
            let mut cmd = match l.kind {
                Kind::Zfs => {
                    let mut c = a(&["zfs", "dataset", "create", &format!("{n}/{}", v.name)]);
                    if !v.mount.is_empty() {
                        c.extend(a(&["-m", &v.mount]));
                    }
                    b.cmd(c, None);
                    continue;
                }
                Kind::Btrfs | Kind::MdBtrfs => a(&["btrfs", "subvolume", "create", &top, &v.name]),
                Kind::MdLvm => a(&[
                    "lvm", "lv", "create", &top, &v.name, "--size", &v.size, "--fs", self.fs,
                ]),
                _ => continue,
            };
            if !v.mount.is_empty() {
                cmd.extend(a(&["--mount", &v.mount]));
            }
            b.cmd(cmd, None);
        }
        for s in self.scheds.iter().filter(|s| s.on) {
            let mut cmd = a(&[
                "schedule", "add", &s.id, "--task", s.task, "--when", &s.when,
            ]);
            match s.task {
                "snapshot" => {
                    let backend = if l.kind == Kind::Zfs { "zfs" } else { "btrfs" };
                    cmd.extend(a(&["--backend", backend, "--target", &s.target]));
                    if l.kind == Kind::Zfs {
                        cmd.push("-r".into());
                    }
                    let keep = parse_keep(&s.keep).unwrap_or_default();
                    for (flag, v) in [
                        "--keep-hourly",
                        "--keep-daily",
                        "--keep-weekly",
                        "--keep-monthly",
                    ]
                    .iter()
                    .zip(keep)
                    {
                        if v > 0 {
                            cmd.extend(a(&[flag, &v.to_string()]));
                        }
                    }
                }
                "snapraid-sync" | "snapraid-scrub" => {}
                _ => cmd.extend(a(&["--target", &s.target])),
            }
            b.cmd(cmd, None);
        }
        vec![b]
    }

    /// The commands that make a new array (and its encryption).
    fn create(&self, b: &mut Block, l: &Layout) {
        let a = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<String>>();
        let n = self.name.as_str();
        let mut disks: Vec<String> = self.picked_disks().iter().map(|d| d.path.clone()).collect();
        // Encryption: a key in bp's store (made first if new), then LUKS under each
        // disk (ZFS, Btrfs) or on the md array.
        let key: Vec<String> = match self.enc {
            1 | 2 => a(&["--key", n]),
            _ => vec![],
        };
        if matches!(self.enc, 1 | 2) && !self.keys.iter().any(|k| k == n) {
            let mut c = a(&["luks", "key", "create", n]);
            if self.enc == 2 {
                c.push("--passphrase".into());
            }
            b.cmd(c, None);
        }
        let luks = |b: &mut Block, dev: &str, mapper: &str| {
            let mut c = a(&["luks", "format", dev, "--name", mapper]);
            c.extend(key.iter().cloned());
            b.cmd(c, None);
            format!("/dev/mapper/{mapper}")
        };
        if self.enc > 0 && matches!(l.kind, Kind::Zfs | Kind::Btrfs) {
            disks = disks
                .iter()
                .enumerate()
                .map(|(i, d)| luks(b, d, &format!("{n}-{}", i + 1)))
                .collect();
        }
        match l.kind {
            Kind::Zfs => {
                let mut cmd = a(&["zfs", "pool", "create", n]);
                if !l.level.is_empty() {
                    cmd.push(l.level.into());
                }
                cmd.extend(disks);
                cmd.extend(a(&["-m", &self.mount]));
                b.cmd(cmd, None);
            }
            Kind::Btrfs => {
                let mut cmd = a(&["btrfs", "create"]);
                cmd.extend(disks);
                let meta = if l.level == "single" { "dup" } else { "raid1" };
                cmd.extend(a(&[
                    "-L",
                    n,
                    "-d",
                    l.level,
                    "-m",
                    meta,
                    "--mount",
                    &self.mount,
                ]));
                b.cmd(cmd, None);
            }
            Kind::MdBtrfs | Kind::MdLvm => {
                let mut cmd = a(&["mdadm", "create", n, "--level", l.level]);
                cmd.extend(disks);
                b.cmd(cmd, None);
                let md = format!("/dev/md/{n}");
                let dev = if self.enc > 0 {
                    luks(b, &md, &format!("{n}_crypt"))
                } else {
                    md
                };
                if l.kind == Kind::MdLvm {
                    b.cmd(a(&["lvm", "vg", "create", n, &dev]), None);
                } else {
                    b.cmd(
                        a(&["btrfs", "create", &dev, "-L", n, "--mount", &self.mount]),
                        None,
                    );
                }
            }
            Kind::Single => {
                let mut cmd = a(&["disk", "format"]);
                cmd.extend(disks);
                cmd.extend(a(&["--fs", l.level, "-L", n, "--mount", &self.mount]));
                b.cmd(cmd, None);
            }
            Kind::Pooled => {
                let (parity, data) = self.pooled_roles();
                // Each disk's mount: where a kept disk is mounted now, else the next
                // free /mnt/diskN (/mnt/parityN).
                let mut used: Vec<String> = self
                    .picked_disks()
                    .iter()
                    .filter_map(|d| d.mounted.clone())
                    .collect();
                let mut place = |d: &DiskRow, prefix: &str| -> String {
                    if let Some(m) = &d.mounted {
                        return m.clone();
                    }
                    let m = self.free_mounts(prefix, 1, &used).remove(0);
                    used.push(m.clone());
                    m
                };
                let dm: Vec<String> = data.iter().map(|d| place(d, "disk")).collect();
                let pm: Vec<String> = parity.iter().map(|d| place(d, "parity")).collect();
                for (d, m) in data.iter().zip(&dm).chain(parity.iter().zip(&pm)) {
                    match (&d.keep, &d.mounted) {
                        (Some(_), Some(_)) => {}
                        (Some(_), None) => b.cmd(a(&["disk", "mount", &d.path, m]), None),
                        (None, _) => b.cmd(a(&["disk", "format", &d.path, "--mount", m]), None),
                    }
                }
                let mut init = a(&["snapraid", "init", "--data"]);
                init.extend(dm.iter().cloned());
                init.push("--parity".into());
                init.extend(pm.iter().cloned());
                b.cmd(init, None);
                let mut pool = a(&["mergerfs", "create", &self.mount]);
                pool.extend(dm.iter().cloned());
                b.cmd(pool, None);
                // Parity covers nothing until the first sync; quick on new disks.
                b.cmd(a(&["snapraid", "sync"]), None);
            }
            Kind::Md => {}
        }
    }

    pub fn commands(&self) -> Vec<Vec<String>> {
        self.blocks()
            .into_iter()
            .flat_map(|b| b.lines)
            .filter_map(|l| match l {
                Line::Cmd { argv, skip: None } => Some(argv),
                _ => None,
            })
            .collect()
    }

    pub fn script(&self) -> String {
        let mut t = String::from(
            "#!/bin/sh\n# Made by `bp configure`. Each bp command checks its disks and asks\n# before it erases one. The script stops at the first command that fails.\n\nset -e\n",
        );
        t.push_str(&super::script::render_blocks(&self.blocks()));
        t
    }

    /// Handle one key; `Some` ends the TUI for that reason.
    pub fn key(&mut self, k: KeyEvent, has: &dyn Fn(&str) -> bool) -> Option<Outcome> {
        if k.kind != KeyEventKind::Press {
            return None;
        }
        // The output window (the running commands, or a past run from the log): its
        // keys only, until it is closed. The new-array plan keeps it open while it runs.
        let shown = if self.watch || self.wizard_job {
            self.job.as_mut()
        } else {
            self.viewing.and_then(|i| self.runs.get_mut(i))
        };
        if let Some(j) = shown {
            let running = j.done.is_none();
            match k.code {
                KeyCode::Up => j.back = j.back.saturating_add(1),
                KeyCode::Down => j.back = j.back.saturating_sub(1),
                KeyCode::PageUp => j.back = j.back.saturating_add(10),
                KeyCode::PageDown => j.back = j.back.saturating_sub(10),
                KeyCode::Enter | KeyCode::Esc if running && !self.wizard_job => self.watch = false,
                KeyCode::Enter | KeyCode::Esc if !running => {
                    if self.watch || self.wizard_job {
                        self.job = None;
                    }
                    self.watch = false;
                    self.wizard_job = false;
                    self.viewing = None;
                }
                _ => {}
            }
            return None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return Some(Outcome::Quit);
        }
        if let Some(cf) = self.confirm.take() {
            return self.key_confirm(k, cf);
        }
        if self.want.is_some() {
            return None;
        }
        if let Some(path) = &mut self.saving {
            match k.code {
                KeyCode::Enter => {
                    let p = path.clone();
                    self.saving = None;
                    if !p.is_empty() {
                        return Some(Outcome::Save(p));
                    }
                }
                KeyCode::Esc => self.saving = None,
                KeyCode::Backspace => {
                    path.pop();
                }
                KeyCode::Char(c) => path.push(c),
                _ => {}
            }
            return None;
        }
        // A start-screen question, menu or text line takes the next key, Esc and q too.
        if self.step == Step::Start && (self.menu.is_some() || self.input.is_some()) {
            return self.key_start(k);
        }
        // Screens with text fields take letters as text; elsewhere q quits.
        let typing = (self.step == Step::Details && self.field < 2)
            || self.step == Step::Volumes
            || (self.step == Step::Schedules && self.col >= 2);
        if !typing && k.code == KeyCode::Char('q') {
            return Some(Outcome::Quit);
        }
        if k.code == KeyCode::Esc {
            self.message = None;
            let adding = self.existing.is_some();
            self.step = match self.step {
                Step::Start if self.screen != Screen::Main => {
                    self.screen = Screen::Main;
                    return None;
                }
                Step::Start => return Some(Outcome::Quit),
                Step::Disks if !self.has_home() => {
                    return Some(Outcome::Quit);
                }
                Step::Disks => {
                    self.start();
                    return None;
                }
                Step::Layout => Step::Disks,
                Step::Details => Step::Layout,
                Step::Volumes if adding => {
                    self.start();
                    return None;
                }
                Step::Volumes => Step::Details,
                Step::Schedules if adding && (self.no_volumes() || self.vols.is_empty()) => {
                    self.start();
                    return None;
                }
                Step::Schedules if self.no_volumes() => Step::Details,
                Step::Schedules => Step::Volumes,
                Step::Review => Step::Schedules,
            };
            self.cursor = 0;
            self.col = 0;
            return None;
        }
        match self.step {
            Step::Start => return self.key_start(k),
            Step::Disks => self.key_disks(k, has),
            Step::Layout => self.key_layout(k),
            Step::Details => self.key_details(k),
            Step::Volumes => self.key_volumes(k),
            Step::Schedules => self.key_schedules(k),
            Step::Review => return self.key_review(k),
        }
        None
    }

    /// Whether the start screen has anything to show (arrays, or disks to wipe).
    pub fn has_home(&self) -> bool {
        !self.arrays.is_empty() || !self.home.disks.is_empty() || !self.home.global.is_empty()
    }

    /// The start screen's content: what `load` read, or (in tests) the arrays alone.
    pub fn home(&self) -> Home {
        if !self.home.arrays.is_empty() || self.arrays.is_empty() {
            return self.home.clone();
        }
        let mut h = self.home.clone();
        h.arrays = self
            .arrays
            .iter()
            .enumerate()
            .map(|(i, e)| ArrayView {
                idx: i,
                name: e.name.clone(),
                head: [e.label.clone(), String::new()],
                vols: e
                    .vols
                    .iter()
                    .map(|v| tree::VolView {
                        name: v.clone(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect();
        h
    }

    /// Check what the commands would do (the screen loop runs their dry runs), then
    /// show that in a window and wait for y or the typed name.
    fn ask(&mut self, what: String, cmds: Vec<Vec<String>>) {
        self.message = Some(format!("{what}: checking what it would do ..."));
        self.want = Some((what, cmds));
    }

    /// The array's own entries: add a volume or schedule, then what it offers.
    fn array_items(&self, i: usize, a: &ArrayView) -> Vec<Item> {
        let mut m: Vec<Item> = vec![];
        if self.arrays.get(a.idx).is_some_and(|e| e.takes_volumes()) {
            m.push(('n', "Add a Volume".to_string(), Act::Add(i, false)));
            m.push(('S', "Add a Schedule".to_string(), Act::Add(i, true)));
        } else {
            m.push(('n', "Add a Schedule".to_string(), Act::Add(i, true)));
        }
        m.extend(a.actions.iter().cloned());
        m
    }

    /// The main screen's content.
    pub fn grid(&self) -> Grid {
        grid::build(&self.home())
    }

    /// The focused row and column, kept on a cell that exists.
    pub fn focus(&self, g: &Grid) -> (usize, Col) {
        if g.rows.is_empty() {
            return (0, Col::Array);
        }
        let row = self.row.min(g.rows.len() - 1);
        if g.has(row, self.gcol) {
            return (row, self.gcol);
        }
        if let Some(r) = g.nearest(row, self.gcol) {
            return (r, self.gcol);
        }
        (g.first_row(g.rows[row].0), Col::Array)
    }

    /// The volume row of the focused cell's block (for Snaps/Jobs/Vol).
    fn vol_at(g: &Grid, row: usize) -> Option<(usize, usize, &grid::VolRow)> {
        let &(b, r) = g.rows.get(row)?;
        g.blocks[b].vols.get(r).map(|v| (b, r, v))
    }

    /// What Enter offers on the focused cell: only what applies to it.
    pub fn menu_items(&self, h: &Home) -> Vec<Item> {
        let g = grid::build(h);
        let (row, col) = self.focus(&g);
        let Some(&(b, r)) = g.rows.get(row) else {
            return grid::spare_items(h);
        };
        let blk = &g.blocks[b];
        let mut m: Vec<Item> = vec![];
        match (col, blk.src) {
            (Col::Array, Src::Array(i)) => m.extend(self.array_items(i, &h.arrays[i])),
            (Col::Array, Src::Disk(i)) => m.extend(h.disks[i].actions.iter().cloned()),
            (Col::Array, Src::Spare) => m.extend(grid::spare_items(h)),
            (Col::Disk, src) => {
                let d = &blk.disks[r];
                if src == Src::Spare && d.blank {
                    m.push((
                        'n',
                        "New Array With This Disk".to_string(),
                        Act::NewWith(d.name.clone()),
                    ));
                }
                m.extend(d.actions.iter().cloned());
                if src == Src::Spare && !d.blank {
                    m.extend(spare_globals(h, d));
                }
            }
            (_, Src::Array(i)) => {
                let v = &blk.vols[r];
                if v.placeholder {
                    m.extend(self.array_items(i, &h.arrays[i]));
                } else {
                    if self
                        .arrays
                        .get(h.arrays[i].idx)
                        .is_some_and(|e| e.takes_volumes())
                    {
                        m.push(('n', "New Volume".to_string(), Act::Add(i, false)));
                    }
                    m.extend(v.v.actions.iter().cloned());
                }
            }
            (_, src) => {
                if let Some(v) = blk.vols.get(r) {
                    m.extend(v.v.actions.iter().cloned());
                }
                // A disk of its own: its wipe and zero are a step away from here too.
                if let Src::Disk(i) = src {
                    for d in &h.disks[i].disks {
                        m.extend(d.actions.iter().cloned());
                    }
                }
            }
        }
        m
    }

    /// The rows of the open snapshot list (newest first) and its heading.
    pub fn snap_rows(&self, g: &Grid) -> (Option<SnapRow>, Vec<SnapRow>) {
        let Screen::Snaps { blk, vol, .. } = self.screen else {
            return (None, vec![]);
        };
        match g.blocks.get(blk).and_then(|b| b.vols.get(vol)) {
            Some(v) => (v.snap_head.clone(), v.snaps.clone().unwrap_or_default()),
            None => (None, vec![]),
        }
    }

    /// The rows of the open jobs list, next run first.
    pub fn job_rows(&self, g: &Grid, h: &Home) -> Vec<SchedView> {
        let Screen::Jobs { filter, .. } = self.screen else {
            return vec![];
        };
        let mut v: Vec<SchedView> = match filter {
            Some((b, r)) => g
                .blocks
                .get(b)
                .and_then(|x| x.vols.get(r))
                .map(|x| x.jobs.clone())
                .unwrap_or_default(),
            None => h.scheds.clone(),
        };
        v.sort_by_key(|s| (s.next.is_none(), s.next, s.id.clone()));
        v
    }

    /// Ctrl+N: a new one of whatever has focus.
    fn new_here(&mut self) -> Option<Outcome> {
        let h = self.home();
        let g = grid::build(&h);
        match self.screen {
            Screen::Snaps { .. } => {
                let (head, _) = self.snap_rows(&g);
                return match head.and_then(|r| r.actions.into_iter().find(|i| i.0 == 'c')) {
                    Some((_, _, act)) => self.act(act),
                    None => {
                        self.message = Some("bp can't take snapshots of this".into());
                        None
                    }
                };
            }
            Screen::Jobs { filter, .. } => {
                let arrays: Vec<usize> = match filter {
                    Some((b, _)) => match g.blocks.get(b).map(|x| x.src) {
                        Some(Src::Array(i)) => vec![i],
                        _ => vec![],
                    },
                    None => (0..h.arrays.len()).collect(),
                };
                return match arrays.as_slice() {
                    [] => {
                        self.message = Some("jobs belong to arrays; this has none".into());
                        None
                    }
                    [i] => self.act(Act::Add(*i, true)),
                    _ => self.act(Act::Sub(
                        "A new job for which array".into(),
                        arrays
                            .iter()
                            .map(|i| {
                                (
                                    ' ',
                                    format!("{} ({})", h.arrays[*i].name, h.arrays[*i].head[0]),
                                    Act::Add(*i, true),
                                )
                            })
                            .collect(),
                    )),
                };
            }
            Screen::Log { .. } => return None,
            Screen::Main => {}
        }
        let (row, col) = self.focus(&g);
        let Some(&(b, r)) = g.rows.get(row) else {
            return self.act(Act::New);
        };
        let blk = &g.blocks[b];
        let why = |s: &str| Some(s.to_string());
        let no: Option<String>;
        match (col, blk.src) {
            (Col::Array, _) => return self.act(Act::New),
            (Col::Disk, Src::Spare) => {
                let d = &blk.disks[r];
                if d.blank {
                    return self.act(Act::NewWith(d.name.clone()));
                }
                no = Some(format!(
                    "{} holds something ({}): wipe it first (Enter)",
                    d.name, d.state
                ));
            }
            (Col::Disk, Src::Array(i)) => match h.arrays[i].actions.iter().find(|x| x.0 == 'a') {
                Some((_, _, act)) => return self.act(act.clone()),
                None if h.free.is_empty() => no = why("no blank disk to add: every disk is in use"),
                None => no = Some(format!("bp can't add a disk to {} here", blk.name)),
            },
            (Col::Disk, Src::Disk(_)) => {
                no = why("this disk isn't an array; a new array: Ctrl+N on the spare block")
            }
            (Col::Vol, Src::Array(i)) => {
                let e = self.arrays.get(h.arrays[i].idx);
                if e.is_some_and(|e| e.takes_volumes()) {
                    return self.act(Act::Add(i, false));
                }
                no = Some(match e.map(|e| e.kind) {
                    Some(Kind::Pooled | Kind::Single) => {
                        format!(
                            "{} has one volume, its pool mount; new folders go inside it",
                            blk.name
                        )
                    }
                    _ => format!(
                        "{} holds no volumes of its own (put LVM or a filesystem on it with the backend's commands)",
                        blk.name
                    ),
                });
            }
            (Col::Snaps, _) => {
                let v = &blk.vols[r];
                match v
                    .snap_head
                    .as_ref()
                    .and_then(|x| x.actions.iter().find(|i| i.0 == 'c'))
                {
                    Some((_, _, act)) => return self.act(act.clone()),
                    None => no = Some(format!("bp can't take snapshots of {}", v.v.name)),
                }
            }
            (Col::Jobs, Src::Array(i)) => return self.act(Act::Add(i, true)),
            _ => no = why("nothing new to make here"),
        }
        self.message = no;
        None
    }

    /// Do what a menu entry (or its shortcut) says.
    fn act(&mut self, act: Act) -> Option<Outcome> {
        match act {
            Act::New => {
                self.existing = None;
                self.cursor = 0;
                self.step = Step::Disks;
            }
            Act::NewWith(name) => {
                self.existing = None;
                self.cursor = 0;
                for (i, d) in self.disks.iter().enumerate() {
                    if d.name == name && d.why.is_none() {
                        self.picked[i] = true;
                        self.cursor = i;
                    }
                }
                self.step = Step::Disks;
            }
            Act::Add(i, schedules_only) => {
                let h = self.home();
                if let Some(a) = h.arrays.get(i) {
                    self.add_to(a.idx, schedules_only);
                }
            }
            Act::Run(..) | Act::Steps(..) | Act::Either(..)
                if self.job.as_ref().is_some_and(|j| j.done.is_none()) =>
            {
                self.message = Some("wait until what is running ends (l shows it)".into());
            }
            Act::Run(what, cmds) => self.ask(what, cmds),
            Act::Show(..) if self.job.as_ref().is_some_and(|j| j.done.is_none()) => {
                self.message = Some("wait until what is running ends (l shows it)".into());
            }
            Act::Show(what, cmd) => {
                self.show_job = true;
                return Some(Outcome::Start(what, vec![cmd]));
            }
            Act::Steps(what, cmds, asks) => {
                // Its own title ("Snapshot Rollback").
                self.want_title.clear();
                self.ask(what, cmds);
                self.want_asks = asks;
            }
            Act::Either(what, yes, no) => {
                self.want_title.clear();
                self.ask(what, vec![yes.cmd]);
                self.want_asks = vec![yes.ask];
                self.want_no = Some(no);
            }
            Act::Input(i) => {
                let init = i.init.clone();
                self.message = Some(format!("{}: {}", i.what, i.prompt));
                self.input = Some((i, init));
            }
            Act::Sub(t, items) => self.menu = Some((t, items, 0)),
        }
        None
    }

    /// The confirmation window's keys: y (or the typed name when it erases data) runs,
    /// Esc cancels, arrows scroll.
    fn key_confirm(&mut self, k: KeyEvent, cf: runner::Confirm) -> Option<Outcome> {
        let out = self.key_confirm_window(k, cf);
        if out.is_none() && self.confirm.is_none() {
            // Cancelled or refused: nothing runs.
            self.wizard_confirm = false;
        }
        out
    }

    fn key_confirm_window(&mut self, k: KeyEvent, mut cf: runner::Confirm) -> Option<Outcome> {
        let word = cf.word().map(String::from);
        match k.code {
            KeyCode::Esc => {
                self.message = Some("cancelled; nothing ran".into());
                return None;
            }
            KeyCode::Tab => {
                cf.details = !cf.details;
                cf.scroll = 0;
            }
            KeyCode::Up => cf.scroll = cf.scroll.saturating_sub(1),
            KeyCode::Down => cf.scroll = cf.scroll.saturating_add(1),
            KeyCode::PageUp => cf.scroll = cf.scroll.saturating_sub(10),
            KeyCode::PageDown => cf.scroll = cf.scroll.saturating_add(10),
            KeyCode::Enter if !cf.runnable() => {
                self.message = Some("bp refused it; nothing ran".into());
                return None;
            }
            _ if !cf.runnable() => {}
            KeyCode::Enter if word.as_deref().is_some_and(|w| cf.typed.trim() != w) => {
                self.message = Some(format!(
                    "type {} exactly to go on (Esc cancels)",
                    word.unwrap_or_default()
                ));
            }
            KeyCode::Backspace => {
                cf.typed.pop();
            }
            KeyCode::Char(c) => cf.typed.push(c),
            // Typed and seen, then Enter: the name (it erases), or yes / no
            // ("Confirm [yes|NO]:"). yes to each question; the last runs it.
            KeyCode::Enter => {
                let t = cf.typed.trim().to_lowercase();
                let go = match &word {
                    Some(_) => true,
                    // "Confirm [yes|NO]:", Enter alone is no.
                    None if t == cf.yes_word() => true,
                    None if t.is_empty() && cf.default_yes => true,
                    None if t.is_empty() || t == "no" || t == "n" => {
                        // Act::Either: no is the other command, with its own question.
                        if let Some(b) = cf.on_no.take() {
                            self.message = None;
                            self.want_title.clear();
                            self.want_asks = vec![b.ask];
                            self.want = Some((cf.what.clone(), vec![b.cmd]));
                            return None;
                        }
                        self.message = Some("cancelled; nothing ran".into());
                        return None;
                    }
                    None => {
                        cf.typed.clear();
                        self.message = Some(format!(
                            "type {}, or no (Enter alone) to cancel",
                            cf.yes_word()
                        ));
                        false
                    }
                };
                if go && cf.asked + 1 < cf.asks.len() {
                    cf.asked += 1;
                    cf.scroll = 0;
                    cf.typed.clear();
                    self.message = None;
                } else if go {
                    self.message = None;
                    return Some(if cf.tty() {
                        Outcome::Exec(cf.cmds())
                    } else {
                        Outcome::Start(cf.what.clone(), cf.cmds())
                    });
                }
            }
            _ => {}
        }
        self.confirm = Some(cf);
        None
    }

    /// Start: the storage selector on top, the tabs under it, a status line at the
    /// bottom. ↑ from the first row goes up to the selector, where ←→ pick another
    /// storage and the tab stays; in the tab, ←→ switch tabs. Enter opens the actions;
    /// letters are their shortcuts.
    fn key_start(&mut self, k: KeyEvent) -> Option<Outcome> {
        if let Some((i, mut text)) = self.input.take() {
            match k.code {
                KeyCode::Esc => {
                    self.message = Some("cancelled".into());
                    return None;
                }
                KeyCode::Enter => {
                    match i.command(&text) {
                        Ok(cmd) => self.ask(i.what.clone(), vec![cmd]),
                        Err(e) => {
                            self.message = Some(format!("{}: {e}", i.what));
                            self.input = Some((i, text));
                        }
                    }
                    return None;
                }
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) => text.push(c),
                _ => {}
            }
            self.input = Some((i, text));
            return None;
        }
        if let Some((title, items, mut i)) = self.menu.take() {
            if hotkey(&k).is_some() {
                let out = self.hot(&k, items.clone());
                if self.menu.is_none()
                    && out.is_none()
                    && self.want.is_none()
                    && self.confirm.is_none()
                {
                    // Nothing on that key here: the menu stays.
                    self.menu = Some((title, items, i));
                }
                return out;
            }
            match k.code {
                KeyCode::Up | KeyCode::Char('k') => i = i.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => i = (i + 1).min(items.len() - 1),
                KeyCode::Enter => {
                    let act = items[i].2.clone();
                    if self.want_title.is_empty() {
                        self.want_title = items[i].1.clone();
                    }
                    return self.act(act);
                }
                _ => return None,
            }
            self.menu = Some((title, items, i));
            return None;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('n') {
            self.message = None;
            return self.new_here();
        }
        match self.screen {
            Screen::Main => self.key_main(k),
            Screen::Snaps { .. } => self.key_snaps(k),
            Screen::Jobs { .. } => self.key_jobs(k),
            Screen::Log { .. } => self.key_log(k),
        }
    }

    /// The main screen: arrows move over the cells (↑↓ in a column, ←→ across);
    /// Enter opens the focused cell's menu, or its list (SNAPS, JOBS).
    fn key_main(&mut self, k: KeyEvent) -> Option<Outcome> {
        let h = self.home();
        let g = grid::build(&h);
        let (row, col) = self.focus(&g);
        self.row = row;
        self.gcol = col;
        let ci = grid::COLS.iter().position(|c| *c == col).unwrap_or(0);
        let moved = |s: &mut App| {
            s.fresh.clear();
            s.message = None;
        };
        match k.code {
            KeyCode::Up | KeyCode::Down => {
                let dir = if k.code == KeyCode::Up { -1 } else { 1 };
                if let Some(r) = g.step(row, col, dir) {
                    self.row = r;
                }
                moved(self);
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                // One block up or down, same column.
                let b = g.rows.get(row).map(|r| r.0).unwrap_or(0);
                let nb = if k.code == KeyCode::PageUp {
                    b.saturating_sub(1)
                } else {
                    (b + 1).min(g.blocks.len().saturating_sub(1))
                };
                self.row = g.first_row(nb);
                moved(self);
            }
            KeyCode::Home => {
                self.row = 0;
                moved(self);
            }
            KeyCode::End => {
                self.row = g.rows.len().saturating_sub(1);
                moved(self);
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                let dir: i64 = if matches!(k.code, KeyCode::Left | KeyCode::BackTab) {
                    -1
                } else {
                    1
                };
                let mut i = ci as i64;
                loop {
                    i += dir;
                    if i < 0 || i >= grid::COLS.len() as i64 {
                        break;
                    }
                    let c = grid::COLS[i as usize];
                    if let Some(r) = g.nearest(row, c) {
                        self.row = r;
                        self.gcol = c;
                        break;
                    }
                }
                moved(self);
            }
            KeyCode::Enter => {
                self.message = None;
                match col {
                    Col::Snaps => {
                        if let Some((b, r, v)) = App::vol_at(&g, row) {
                            if v.snaps.is_none() {
                                self.message =
                                    Some("this kind of volume has no snapshots in bp".into());
                                return None;
                            }
                            let unmeasured = v
                                .snaps
                                .as_ref()
                                .is_some_and(|s| s.iter().any(|x| x.bytes.is_none()));
                            if let Some(head) = v.snap_head.as_ref().filter(|_| unmeasured) {
                                if head.name.starts_with('/') {
                                    self.want_sizes = Some(head.name.clone());
                                }
                            }
                            self.screen = Screen::Snaps {
                                blk: b,
                                vol: r,
                                sel: 0,
                            };
                        }
                    }
                    Col::Jobs => {
                        if let Some((b, r, _)) = App::vol_at(&g, row) {
                            self.screen = Screen::Jobs {
                                filter: Some((b, r)),
                                sel: 0,
                            };
                        }
                    }
                    _ => {
                        let items = self.menu_items(&h);
                        if items.is_empty() {
                            self.message = Some("nothing bp can do with this yet".into());
                        } else {
                            self.menu = Some((menu_title(&g, row, col), items, 0));
                        }
                    }
                }
            }
            KeyCode::Delete | KeyCode::Char('r')
                if hotkey(&k).is_some() && matches!(col, Col::Array | Col::Disk | Col::Vol) =>
            {
                return self.hot(&k, self.menu_items(&h));
            }
            KeyCode::Char('j') => {
                self.screen = Screen::Jobs {
                    filter: None,
                    sel: 0,
                };
            }
            KeyCode::Char('l') => self.open_log(),
            _ => {}
        }
        None
    }

    /// Delete or Ctrl+R: the entry of `items` on that key (remove/destroy, run now),
    /// with its usual confirmation; says so when there is none.
    fn hot(&mut self, k: &KeyEvent, items: Vec<Item>) -> Option<Outcome> {
        let key = hotkey(k)?;
        match items.into_iter().find(|i| i.0 == key) {
            Some((_, label, act)) => {
                self.menu = None;
                if self.want_title.is_empty() {
                    self.want_title = label;
                }
                self.act(act)
            }
            None => {
                self.message = Some(format!(
                    "nothing on {} here",
                    if key == 'd' { "Delete" } else { "Ctrl+R" }
                ));
                None
            }
        }
    }

    fn open_log(&mut self) {
        if self.runs.is_empty() && self.job.is_none() {
            self.message = Some("nothing ran yet in this session".into());
            return;
        }
        if self.job.as_ref().is_some_and(|j| j.done.is_none()) {
            self.watch = true;
            return;
        }
        self.screen = Screen::Log { sel: 0 };
    }

    fn key_snaps(&mut self, k: KeyEvent) -> Option<Outcome> {
        let Screen::Snaps { blk, vol, sel } = self.screen else {
            return None;
        };
        let g = self.grid();
        let (head, rows) = self.snap_rows(&g);
        let sel = sel.min(rows.len().saturating_sub(1));
        let set = |s: &mut App, n: usize| s.screen = Screen::Snaps { blk, vol, sel: n };
        match k.code {
            KeyCode::Up => set(self, sel.saturating_sub(1)),
            KeyCode::Down => set(self, (sel + 1).min(rows.len().saturating_sub(1))),
            KeyCode::Delete if !rows.is_empty() => {
                if let Some(r) = rows.get(sel) {
                    return self.hot(&k, r.actions.clone());
                }
            }
            KeyCode::Enter => match rows.get(sel) {
                Some(r) => self.menu = Some(("Snapshot Options".into(), r.actions.clone(), 0)),
                None => self.message = Some("no snapshots yet: Ctrl+N takes one".into()),
            },
            KeyCode::Char('p') => {
                if let Some((_, _, act)) =
                    head.and_then(|h| h.actions.into_iter().find(|i| i.0 == 'p'))
                {
                    return self.act(act);
                }
            }
            KeyCode::Char('l') => self.open_log(),
            _ => {}
        }
        None
    }

    fn key_jobs(&mut self, k: KeyEvent) -> Option<Outcome> {
        let Screen::Jobs { filter, sel } = self.screen else {
            return None;
        };
        let h = self.home();
        let g = grid::build(&h);
        let rows = self.job_rows(&g, &h);
        let sel = sel.min(rows.len().saturating_sub(1));
        let set = |s: &mut App, f: Option<(usize, usize)>, n: usize| {
            s.screen = Screen::Jobs { filter: f, sel: n }
        };
        match k.code {
            KeyCode::Up => set(self, filter, sel.saturating_sub(1)),
            KeyCode::Down => set(self, filter, (sel + 1).min(rows.len().saturating_sub(1))),
            KeyCode::Char('a') => set(self, None, 0),
            KeyCode::Delete | KeyCode::Char('r') if hotkey(&k).is_some() => {
                if let Some(s) = rows.get(sel) {
                    return self.hot(&k, job_items(&s.id));
                }
            }
            KeyCode::Enter => match rows.get(sel) {
                Some(s) => self.menu = Some(("Job Options".into(), job_items(&s.id), 0)),
                None => self.message = Some("no jobs here: Ctrl+N adds one".into()),
            },
            KeyCode::Char('l') => self.open_log(),
            _ => {}
        }
        None
    }

    fn key_log(&mut self, k: KeyEvent) -> Option<Outcome> {
        let Screen::Log { sel } = self.screen else {
            return None;
        };
        let n = self.runs.len();
        match k.code {
            KeyCode::Up => {
                self.screen = Screen::Log {
                    sel: sel.saturating_sub(1),
                }
            }
            KeyCode::Down => {
                self.screen = Screen::Log {
                    sel: (sel + 1).min(n.saturating_sub(1)),
                }
            }
            // Newest first on the screen.
            KeyCode::Enter if n > 0 => self.viewing = Some(n - 1 - sel.min(n - 1)),
            _ => {}
        }
        None
    }

    /// Add volumes or schedules to array `i` of this box.
    fn add_to(&mut self, i: usize, schedules_only: bool) {
        let e = self.arrays[i].clone();
        self.name = e.name.clone();
        self.mount = e.mount.clone();
        self.fs = "xfs";
        self.enc = 0;
        self.layouts = vec![Layout {
            needs: vec![],
            why: String::new(),
            kind: e.kind,
            level: "",
            label: e.label.clone(),
            usable: 0,
            fail: 0,
            about: "",
        }];
        self.layout = 0;
        let vols = e.takes_volumes() && !schedules_only;
        self.existing = Some(e);
        if vols {
            self.enter_volumes();
        } else {
            self.vols.clear();
            self.enter_schedules();
        }
    }

    fn key_disks(&mut self, k: KeyEvent, has: &dyn Fn(&str) -> bool) {
        let len = self.disks.len();
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(len.saturating_sub(1))
            }
            KeyCode::Char(' ') => {
                if let Some(d) = self.disks.get(self.cursor) {
                    match &d.why {
                        Some(w) if w.starts_with("holds") => {
                            self.message = Some(format!(
                                "{} {w}; free it with: bp disk wipe {}",
                                d.name, d.name
                            ))
                        }
                        Some(w) => self.message = Some(format!("{}: {w}", d.name)),
                        None => {
                            self.picked[self.cursor] = !self.picked[self.cursor];
                            self.message = None;
                        }
                    }
                }
            }
            KeyCode::Enter => {
                if self.picked.iter().any(|p| *p) {
                    self.message = None;
                    self.enter_layout(has);
                    if let Some(l) = self.layouts.first().filter(|l| !l.ok()) {
                        // Nothing fits: the layouts still show, dimmed, each with why.
                        self.message = Some(format!(
                            "nothing can be made from these disks yet; e.g. {}: {}",
                            l.label,
                            l.reason(self.family)
                        ));
                    }
                } else {
                    self.message = Some("tick at least one disk with Space".into());
                }
            }
            _ => {}
        }
    }

    fn key_layout(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.layout = self.layout.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.layout = (self.layout + 1).min(self.layouts.len().saturating_sub(1))
            }
            KeyCode::Enter => match self.layouts.get(self.layout) {
                Some(l) if !l.ok() => {
                    self.message = Some(format!("{}: {}", l.label, l.reason(self.family)))
                }
                _ => {
                    self.message = None;
                    self.enter_details()
                }
            },
            _ => {}
        }
    }

    fn key_details(&mut self, k: KeyEvent) {
        // Fields: 0 name, 1 mount (or LVM filesystem).
        let lvm = self.kind() == Kind::MdLvm;
        match k.code {
            KeyCode::Up | KeyCode::BackTab => self.field = self.field.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.field = (self.field + 1).min(self.fields() - 1),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if lvm && self.field == 1 => {
                self.fs = if self.fs == "xfs" { "ext4" } else { "xfs" };
            }
            KeyCode::Right | KeyCode::Char(' ') if self.field == 2 => {
                self.enc = (self.enc + 1) % ENC.len()
            }
            KeyCode::Left if self.field == 2 => self.enc = (self.enc + ENC.len() - 1) % ENC.len(),
            _ if self.field == 2 && k.code != KeyCode::Enter => {}
            KeyCode::Backspace => {
                if self.field == 0 {
                    self.name.pop();
                } else if !lvm {
                    self.mount.pop();
                }
            }
            KeyCode::Char(c) => {
                if self.field == 0 {
                    // The mount point follows the name until it is edited.
                    let follows = self.mount == format!("/srv/{}", self.name);
                    self.name.push(c);
                    if follows {
                        self.mount = format!("/srv/{}", self.name);
                    }
                } else if !lvm {
                    self.mount.push(c);
                }
            }
            KeyCode::Enter => match self.check_details() {
                Ok(()) => {
                    self.message = None;
                    if self.no_volumes() {
                        self.vols.clear();
                        self.enter_schedules();
                    } else {
                        self.enter_volumes();
                    }
                }
                Err(e) => self.message = Some(e),
            },
            _ => {}
        }
    }

    pub fn cols(&self) -> usize {
        if self.sized() { 3 } else { 2 }
    }

    fn key_volumes(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('n') if ctrl => {
                self.vols.push(Vol {
                    name: format!("vol{}", self.vols.len() + 1),
                    mount: String::new(),
                    size: if self.sized() {
                        "10G".into()
                    } else {
                        String::new()
                    },
                });
                self.cursor = self.vols.len() - 1;
                self.col = 0;
            }
            KeyCode::Char('d') if ctrl => {
                if self.cursor < self.vols.len() {
                    self.vols.remove(self.cursor);
                    self.cursor = self.cursor.min(self.vols.len().saturating_sub(1));
                }
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(self.vols.len().saturating_sub(1)),
            KeyCode::Tab | KeyCode::Right => self.col = (self.col + 1) % self.cols(),
            KeyCode::BackTab | KeyCode::Left => {
                self.col = (self.col + self.cols() - 1) % self.cols()
            }
            KeyCode::Backspace => {
                if let Some(f) = self.vol_field() {
                    f.pop();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(f) = self.vol_field() {
                    f.push(c);
                }
            }
            KeyCode::Enter => match self.check_volumes() {
                Ok(()) => {
                    self.message = None;
                    self.enter_schedules();
                }
                Err(e) => self.message = Some(e),
            },
            _ => {}
        }
    }

    fn vol_field(&mut self) -> Option<&mut String> {
        let col = self.col;
        let sized = self.sized();
        let v = self.vols.get_mut(self.cursor)?;
        Some(match (col, sized) {
            (0, _) => &mut v.name,
            (1, true) => &mut v.size,
            _ => &mut v.mount,
        })
    }

    /// Tasks a schedule of this array can run (what Ctrl+N and Space on TASK offer).
    pub fn sched_tasks(&self) -> Vec<&'static str> {
        let kind = self.kind();
        let mut t = vec![];
        if kind == Kind::Pooled {
            t.extend(["snapraid-sync", "snapraid-scrub"]);
        } else if kind != Kind::Single {
            t.push("scrub");
        }
        t.push("check");
        if matches!(kind, Kind::Zfs | Kind::Btrfs | Kind::MdBtrfs)
            && !self.snapshot_target().is_empty()
        {
            t.push("snapshot");
        }
        t
    }

    /// A free schedule id for this task: TASK-NAME, then TASK-NAME-2, ...
    fn free_sched_id(&self, task: &str, skip: usize) -> String {
        let short = match task {
            "snapraid-sync" => "sync",
            "snapraid-scrub" => "scrub",
            "snapshot" => "snap",
            t => t,
        };
        let base = format!("{short}-{}", self.name);
        let used = |id: &str| {
            self.sched_ids.iter().any(|x| x == id)
                || self
                    .scheds
                    .iter()
                    .enumerate()
                    .any(|(i, s)| i != skip && s.id == id)
        };
        let mut id = base.clone();
        let mut n = 2;
        while used(&id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        id
    }

    /// Make row `i` run `task`, with that task's target, timing and retention.
    fn set_task(&mut self, i: usize, task: &'static str) {
        let target = self.sched_target(task);
        let id = self.free_sched_id(task, i);
        let s = &mut self.scheds[i];
        s.task = task;
        s.id = id;
        s.target = target;
        s.when = match task {
            "snapraid-sync" => "*-*-* 03:00".into(),
            "snapraid-scrub" => "Sun 05:00".into(),
            "scrub" => "monthly".into(),
            _ => "daily".into(),
        };
        s.keep = if task == "snapshot" {
            "7d".into()
        } else {
            String::new()
        };
        s.about = task_about(task).into();
    }

    fn check_scheds(&self) -> Result<(), String> {
        let on: Vec<&Sched> = self.scheds.iter().filter(|s| s.on).collect();
        for (i, s) in on.iter().enumerate() {
            if s.when.trim().is_empty() {
                return Err(format!(
                    "{}: say when (daily, weekly, Sun 03:00, ...)",
                    s.id
                ));
            }
            if on[..i].iter().any(|o| o.id == s.id) || self.sched_ids.contains(&s.id) {
                return Err(format!("schedule id {} is used twice", s.id));
            }
            if s.task == "snapshot" {
                parse_keep(&s.keep).map_err(|e| format!("{}: {e}", s.id))?;
                let ok = match self.kind() {
                    Kind::Zfs => {
                        s.target == self.name || s.target.starts_with(&format!("{}/", self.name))
                    }
                    _ => s.target.starts_with('/'),
                };
                if !ok {
                    return Err(format!(
                        "{}: snapshot target is {} (or a {} below it)",
                        s.id,
                        self.snapshot_target(),
                        if self.kind() == Kind::Zfs {
                            "dataset"
                        } else {
                            "path"
                        }
                    ));
                }
            }
        }
        Ok(())
    }

    /// The text column with focus on the current row, when it can be edited there.
    fn sched_field(&mut self) -> Option<&mut String> {
        let col = self.col;
        let s = self.scheds.get_mut(self.cursor)?;
        match col {
            2 if s.task == "snapshot" => Some(&mut s.target),
            3 => Some(&mut s.when),
            4 if s.task == "snapshot" => Some(&mut s.keep),
            _ => None,
        }
    }

    fn key_schedules(&mut self, k: KeyEvent) {
        let len = self.scheds.len();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('n') if ctrl => {
                let tasks = self.sched_tasks();
                let task = tasks
                    .iter()
                    .find(|t| !self.scheds.iter().any(|s| s.task == **t))
                    .or(tasks.first())
                    .copied()
                    .unwrap_or("check");
                self.scheds.push(Sched {
                    on: true,
                    id: String::new(),
                    task,
                    target: String::new(),
                    when: String::new(),
                    keep: String::new(),
                    about: String::new(),
                });
                self.cursor = self.scheds.len() - 1;
                self.set_task(self.cursor, task);
                self.col = 1;
                self.message =
                    Some("Space on TASK changes the task; Tab to edit target, when, keep".into());
            }
            KeyCode::Char('d') if ctrl => {
                if self.cursor < len {
                    self.scheds.remove(self.cursor);
                    self.cursor = self.cursor.min(self.scheds.len().saturating_sub(1));
                }
            }
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(len.saturating_sub(1)),
            KeyCode::Char('k') if self.col < 2 => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('j') if self.col < 2 => {
                self.cursor = (self.cursor + 1).min(len.saturating_sub(1))
            }
            KeyCode::Tab | KeyCode::Right => self.col = (self.col + 1) % SCHED_COLS,
            KeyCode::BackTab | KeyCode::Left => self.col = (self.col + SCHED_COLS - 1) % SCHED_COLS,
            KeyCode::Char(' ') if self.col == 0 => {
                if let Some(s) = self.scheds.get_mut(self.cursor) {
                    s.on = !s.on;
                }
            }
            KeyCode::Char(' ') if self.col == 1 && self.cursor < len => {
                let tasks = self.sched_tasks();
                let cur = self.scheds[self.cursor].task;
                let next = tasks
                    .iter()
                    .position(|t| *t == cur)
                    .map(|i| tasks[(i + 1) % tasks.len()])
                    .unwrap_or(tasks[0]);
                self.set_task(self.cursor, next);
            }
            KeyCode::Backspace => {
                if let Some(f) = self.sched_field() {
                    f.pop();
                }
            }
            KeyCode::Enter => match self.check_scheds() {
                Err(e) => self.message = Some(e),
                Ok(()) => {
                    self.message = None;
                    self.scroll = 0;
                    self.ran = 0;
                    self.step = Step::Review;
                }
            },
            KeyCode::Char(c) if self.col >= 2 => match self.sched_field() {
                Some(f) => f.push(c),
                None => self.message = Some("only snapshots have a target and keep to edit".into()),
            },
            _ => {}
        }
    }

    fn key_review(&mut self, k: KeyEvent) -> Option<Outcome> {
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll = self.scroll.saturating_add(1),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::Char('s') => {
                self.saving = Some(
                    self.output
                        .clone()
                        .unwrap_or_else(|| format!("bp-configure-{}.sh", self.name)),
                );
            }
            KeyCode::Enter | KeyCode::Char('r') => {
                if self.dry_run || self.output.is_some() {
                    self.message = Some("dry run: s saves the script, q quits".into());
                } else {
                    return Some(Outcome::Run);
                }
            }
            _ => {}
        }
        None
    }
}

/// Disks for the first screen, free ones first.
fn disk_rows(m: &Machine, host: &dyn crate::host::Host) -> Vec<DiskRow> {
    let mut rows: Vec<DiskRow> = m
        .inv
        .disks
        .iter()
        .map(|d| {
            let sole = super::format::sole_fs(m, host, &d.name).ok();
            let mut keep = None;
            let mut mounted = None;
            let why = if let Some(s) = safety::system_use(m, &d.name) {
                Some(format!("this box's system ({s})"))
            } else if let Some(a) = safety::arrays_using(m, &d.name).first() {
                Some(format!("in array {a}"))
            } else if let Some((k, fs, _)) = sole {
                mounted = m
                    .block
                    .mounts
                    .iter()
                    .find(|mt| mt.dev.as_deref() == Some(k.as_str()))
                    .map(|mt| mt.target.clone());
                keep = Some(fs);
                None
            } else if !(d.is_free() && d.used_by.is_empty()) {
                let what: Vec<String> = if d.partitions.is_empty() {
                    d.used_by.iter().map(|u| u.what.clone()).collect()
                } else {
                    d.partitions
                        .iter()
                        .map(|p| match &p.fstype {
                            Some(f) => format!("{} {f}", p.name),
                            None => p.name.clone(),
                        })
                        .collect()
                };
                Some(format!("holds {}", what.join(", ")))
            } else {
                None
            };
            DiskRow {
                path: safety::stable_path(m, host, &d.name),
                name: d.name.clone(),
                size: d.size,
                kind: d.kind.clone(),
                model: d.model.clone().unwrap_or_else(|| "-".into()),
                serial: d.serial.clone().unwrap_or_else(|| "-".into()),
                why,
                keep,
                mounted,
            }
        })
        .collect();
    rows.sort_by_key(|r| r.why.is_some());
    rows
}

/// An array of this box as the start screen offers it.
fn existing(a: &crate::model::Array) -> Existing {
    use crate::model::Backend as B;
    let (kind, label) = match a.backends.as_slice() {
        [B::Zfs] => (Kind::Zfs, "ZFS pool"),
        [B::Btrfs] => (Kind::Btrfs, "Btrfs"),
        [B::Lvm] => (Kind::MdLvm, "LVM volume group"),
        // Btrfs on md: subvolumes are added the same way as on Btrfs.
        [B::Mdadm] if a.layers.last().is_some_and(|l| l == "btrfs") => {
            (Kind::MdBtrfs, "md array with Btrfs")
        }
        [B::Mdadm] => (Kind::Md, "md array"),
        [.., B::Snapraid] => (Kind::Pooled, "mergerfs + SnapRAID"),
        _ => (Kind::Single, "mergerfs pool"),
    };
    let own = |v: &&crate::model::Volume| match kind {
        Kind::Zfs => v.name == a.name,
        _ => v.name.trim_matches('/').is_empty(),
    };
    let mount = match kind {
        Kind::Zfs | Kind::Btrfs | Kind::MdBtrfs => a
            .volumes
            .iter()
            .find(own)
            .and_then(|v| v.mountpoint.clone())
            .or(a.mountpoint.clone())
            .unwrap_or_default(),
        _ => String::new(),
    };
    let prefix = format!("{}/", a.name);
    let vols = a
        .volumes
        .iter()
        .filter(|v| !own(v))
        .map(|v| {
            v.name
                .strip_prefix(&prefix)
                .unwrap_or(&v.name)
                .trim_matches('/')
                .to_string()
        })
        .collect();
    Existing {
        name: a.name.clone(),
        kind,
        label: label.into(),
        mount,
        vols,
    }
}

/// Mount points in use: mounted now or named in /etc/fstab.
fn taken(c: &Ctx, m: &Machine) -> Vec<String> {
    let mut t: Vec<String> = vec![];
    if let Some(mounts) = c.host.read("/proc/mounts") {
        t.extend(
            mounts
                .lines()
                .filter_map(|l| l.split_whitespace().nth(1).map(String::from)),
        );
    }
    if let Some(f) = c.host.read("/etc/fstab") {
        t.extend(
            f.lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .filter_map(|l| l.split_whitespace().nth(1).map(String::from)),
        );
    }
    for a in &m.inv.arrays {
        t.extend(a.volumes.iter().filter_map(|v| v.mountpoint.clone()));
    }
    t.retain(|p| p.starts_with('/') && p != "/");
    t
}

pub fn run(c: &Ctx, a: &ConfigureArgs) -> Result<u8, String> {
    if c.json()
        || c.exec.no_input
        || !std::io::stdin().is_terminal()
        || !std::io::stdout().is_terminal()
    {
        return Err("bp configure needs a terminal; without one, use the backend commands (bp zfs pool create, ...) or a script from bp config script".into());
    }
    let has = |p: &str| c.host.has(p);
    let mut app = load(c, a)?;
    let bp = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "bp".into());
    let env = Env { c, a, bp: &bp };
    loop {
        let outcome = tui(&mut app, &has, &env)?;
        match outcome {
            Outcome::Quit => {
                println!("bp configure: nothing changed");
                return Ok(0);
            }
            // Only for commands that ask for a passphrase on the terminal.
            Outcome::Exec(cmds) => {
                let mut ok = true;
                let mut shown = vec![];
                let mut log = runner::Job::new("on the terminal".into(), vec![]);
                for cmd in &cmds {
                    let mut argv: Vec<String> = vec![];
                    if c.exec.dry_run {
                        argv.push("-n".into());
                    }
                    argv.extend(cmd.iter().cloned());
                    let line = runner::shown(&argv);
                    println!("\n$ {line}");
                    shown.push(line.clone());
                    ok = std::process::Command::new(&bp)
                        .args(&argv)
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    log.note(&format!(
                        "$ {line}\n(ran on the terminal, output not logged: {})",
                        if ok { "worked" } else { "failed" }
                    ));
                    if !ok {
                        break;
                    }
                }
                eprint!("\nPress Enter to go back to bp configure: ");
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
                reload(&mut app, &env)?;
                let last = shown.last().cloned().unwrap_or_default();
                app.message = Some(if ok {
                    format!("done: {}", shown.join(", "))
                } else {
                    format!("{last} stopped (see its output above); nothing after it ran")
                });
            }
            Outcome::Save(path) => {
                std::fs::write(&path, app.script())
                    .map_err(|e| format!("could not write {path}: {e}"))?;
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
                println!("wrote {path}: read it, then run it with sh {path}");
                return Ok(0);
            }
            // The plan has LUKS commands that ask for a passphrase: on the terminal.
            Outcome::Run => {
                if let Some(code) = run_plan(&mut app, &bp) {
                    return Ok(code);
                }
            }
            Outcome::Start(..) => {}
        }
    }
}

/// What the screen loop needs to check and run bp commands, and to read the box again.
struct Env<'a> {
    c: &'a Ctx<'a>,
    a: &'a ConfigureArgs,
    bp: &'a str,
}

/// Read the box again after commands ran, keeping the focus on the same cell (by the
/// block's name), and mark what is new.
fn reload(app: &mut App, env: &Env) -> Result<(), String> {
    let old = app.grid();
    let (row, col) = app.focus(&old);
    let at = old
        .rows
        .get(row)
        .map(|&(b, r)| (old.blocks[b].name.clone(), r));
    let keys_old = cell_keys(&old);
    let mut n = load(env.c, env.a)?;
    n.job = app.job.take();
    n.runs = std::mem::take(&mut app.runs);
    n.viewing = app.viewing;
    n.watch = app.watch;
    n.wizard_job = app.wizard_job;
    n.top = app.top.clone();
    if n.step == Step::Start && app.step == Step::Start {
        n.screen = match app.screen {
            Screen::Log { sel } => Screen::Log { sel },
            // Run Now, Remove Job: back to the jobs list, where you were.
            Screen::Jobs { filter, sel } => Screen::Jobs { filter, sel },
            _ => Screen::Main,
        };
    }
    // reload read the jobs just now; a poll still on its way is older.
    n.job_polled = Some(std::time::Instant::now());
    let g = n.grid();
    n.gcol = col;
    if let Some((name, r)) = at {
        if let Some(b) = g.blocks.iter().position(|x| x.name == name) {
            n.row = g.first_row(b) + r.min(g.blocks[b].height() - 1);
        }
    }
    let keys_new = cell_keys(&g);
    n.fresh = keys_new
        .iter()
        .filter(|k| !keys_old.contains(k))
        .cloned()
        .collect();
    // Focus the first new cell (a new volume, the disk that just joined).
    if let Some((r, c)) = first_fresh(&g, &n.fresh) {
        n.row = r;
        n.gcol = c;
    }
    *app = n;
    Ok(())
}

/// Every cell's key, for marking what a change added: `b:tank`, `d:tank/sdf`,
/// `v:tank/photos`.
fn cell_keys(g: &Grid) -> Vec<String> {
    let mut out = vec![];
    for b in &g.blocks {
        out.push(format!("b:{}", b.name));
        out.extend(b.disks.iter().map(|d| format!("d:{}/{}", b.name, d.name)));
        out.extend(
            b.vols
                .iter()
                .filter(|v| !v.placeholder)
                .map(|v| format!("v:{}", v.v.full)),
        );
    }
    out
}

fn first_fresh(g: &Grid, fresh: &[String]) -> Option<(usize, Col)> {
    for (i, &(b, r)) in g.rows.iter().enumerate() {
        let blk = &g.blocks[b];
        if r == 0 && fresh.contains(&format!("b:{}", blk.name)) {
            return Some((i, Col::Array));
        }
        if let Some(v) = blk.vols.get(r) {
            if fresh.contains(&format!("v:{}", v.v.full)) {
                return Some((i, Col::Vol));
            }
        }
        if let Some(d) = blk.disks.get(r) {
            if fresh.contains(&format!("d:{}/{}", blk.name, d.name)) {
                return Some((i, Col::Disk));
            }
        }
    }
    None
}

/// The menu entries of a job: Ctrl+R runs it now, Delete removes it.
fn job_items(id: &str) -> Vec<Item> {
    vec![
        (
            'R',
            "Run Now".into(),
            Act::Run(
                format!("Run job {id} now"),
                vec![tree::argv(&["schedule", "run", id, "--no-wait"])],
            ),
        ),
        (
            'o',
            "Show Output".into(),
            Act::Show(
                format!("Output of job {id}"),
                tree::argv(&["schedule", "log", id]),
            ),
        ),
        (
            'd',
            "Remove Job".into(),
            Act::Run(
                format!("Remove job {id}"),
                vec![tree::argv(&["schedule", "rm", id])],
            ),
        ),
    ]
}

/// The menu key a key press stands for: Delete = 'd' (remove, destroy, wipe),
/// Ctrl+R = 'R' (run now). Other letters are not shortcuts.
pub fn hotkey(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Delete => Some('d'),
        KeyCode::Char('r') if k.modifiers.contains(KeyModifiers::CONTROL) => Some('R'),
        _ => None,
    }
}

/// What a main-screen menu is about.
fn menu_title(g: &Grid, row: usize, col: Col) -> String {
    let src = g.rows.get(row).map(|(b, _)| g.blocks[*b].src);
    match (col, src) {
        (Col::Array, Some(Src::Spare)) => "Spare Disks Options",
        (Col::Array, Some(Src::Disk(_))) | (Col::Disk, _) => "Disk Options",
        (Col::Array, _) => "Array Options",
        _ => "Volume Options",
    }
    .into()
}

/// The commands all ended: read the box again and say how it went on the bottom line;
/// the run goes into the log (`l`), and opens there by itself when it failed. The
/// new-array plan goes on from the failed command instead.
fn finished(app: &mut App, env: &Env) -> Result<(), String> {
    let Some(j) = app.job.as_ref() else {
        return Ok(());
    };
    let (ok, worked, total) = (j.done == Some(true), j.ok, j.cmds.len());
    if app.wizard_job && !ok {
        app.ran += worked;
        app.message = Some(format!(
            "command {} failed (see its output); fix it here or quit; {} already ran",
            app.ran + 1,
            app.ran
        ));
        return Ok(());
    }
    let what = j.what.clone();
    if app.wizard_job {
        app.step = Step::Start;
        app.wizard_job = false;
    }
    if let Some(j) = app.job.take() {
        app.runs.push(j);
    }
    let watching = std::mem::take(&mut app.watch);
    if std::mem::take(&mut app.show_job) {
        // Show Output: the window stays until Enter or Esc (unless already closed).
        if watching {
            app.viewing = Some(app.runs.len() - 1);
        }
        app.message = None;
        return Ok(());
    }
    reload(app, env)?;
    let n = |k: usize| format!("{k} command{}", if k == 1 { "" } else { "s" });
    app.message = Some(if ok {
        format!("✓ {what} · ▸ {} (l)", n(total))
    } else {
        app.viewing = Some(app.runs.len() - 1);
        format!(
            "✗ {what}: command {} of {total} failed; nothing after it ran · ▸ l",
            worked + 1
        )
    });
    Ok(())
}

/// Read the box and set up the screens (again after a destroy or wipe).
fn load(c: &Ctx, a: &ConfigureArgs) -> Result<App, String> {
    let m = c.machine();
    let disks = disk_rows(&m, c.host);
    let mut app = App::new(disks);
    app.dry_run = c.exec.dry_run;
    app.family = crate::doctor::family(c.host);
    app.output = a.output.clone();
    app.taken = taken(c, &m);
    app.names = m.inv.arrays.iter().map(|a| a.name.clone()).collect();
    app.arrays = m.inv.arrays.iter().map(existing).collect();
    app.keys = super::luks::stored_keys(c)
        .into_iter()
        .map(|(n, _, _)| n)
        .collect();
    let mut x = tree::Extra {
        now: crate::timeutil::now(),
        ..Default::default()
    };
    // What `bp volume unmount` left commented in fstab; UUID= sources resolved to
    // their device, so each can be matched to its volume.
    x.unmounted = super::format::unmounted_lines(&c.host.read("/etc/fstab").unwrap_or_default())
        .into_iter()
        .map(|(path, src, opts)| {
            let dev = src
                .strip_prefix("UUID=")
                .and_then(|u| c.host.run_root(&["blkid", "-U", u]).filter(|o| o.ok))
                .map(|o| o.stdout.trim().to_string())
                .filter(|d| !d.is_empty())
                .unwrap_or(src);
            (path, dev, opts)
        })
        .collect();
    if let Some(cfg) = c
        .host
        .read(super::schedule::CONFIG)
        .and_then(|t| super::schedule::load(&t).ok())
    {
        for s in cfg.schedules {
            x.scheds.push(SchedView {
                id: s.id.clone(),
                task: s.task.clone(),
                target: s.target.clone().unwrap_or_default(),
                when: s.when.clone(),
                ..Default::default()
            });
            x.timers
                .insert(s.id.clone(), super::schedule::job_state(c, &s.id, &s.task));
            app.sched_have
                .push((s.task.clone(), s.target.clone().unwrap_or_default()));
            app.sched_ids.push(s.id);
        }
    }
    x.snaps = super::snapshot::overview(c, &m);
    x.snap_totals = super::snapshot::zfs_snapshot_totals(c);
    for a in &m.inv.arrays {
        if let Some(r) = super::repair::rebuild_state(c, a).filter(|r| r.running) {
            let pct = r.percent.map(|p| format!(" {p:.1}%")).unwrap_or_default();
            let left = r.left.map(|l| format!(", {l} left")).unwrap_or_default();
            x.rebuilds
                .insert(a.name.clone(), format!("{}{pct}{left}", r.what));
        }
    }
    if c.host.has("zpool") {
        if let Some(o) =
            c.host
                .run_root(&["zpool", "import", "-d", "/dev/disk/by-id", "-d", "/dev"])
        {
            x.importable = super::zfs::importable(&format!("{}{}", o.stdout, o.stderr))
                .iter()
                .filter_map(|v| v["name"].as_str().map(String::from))
                .filter(|n| !app.names.contains(n))
                .collect();
        }
    }
    if let Some(conf) = ["/etc/mdadm/mdadm.conf", "/etc/mdadm.conf"]
        .iter()
        .find_map(|p| c.host.read(p))
    {
        x.assemble = conf
            .lines()
            .filter_map(|l| l.strip_prefix("ARRAY "))
            .filter_map(|l| l.split_whitespace().next())
            .map(|d| d.rsplit('/').next().unwrap_or(d).to_string())
            .filter(|n| !m.block.devs.contains_key(n) && !app.names.contains(n))
            .filter(|n| !n.starts_with("md") || !m.block.devs.contains_key(n))
            .collect();
        // Names like /dev/md/data run as md127: running ones are in the inventory.
        let running: Vec<String> = m
            .inv
            .arrays
            .iter()
            .filter(|a| a.backends.contains(&crate::model::Backend::Mdadm))
            .map(|a| a.name.clone())
            .collect();
        x.assemble.retain(|n| !running.contains(n));
    }
    if let Some(ct) = c.host.read("/etc/crypttab") {
        let open = c.host.list("/dev/mapper");
        x.locked = ct
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .filter_map(|l| l.split_whitespace().next())
            .filter(|n| !open.iter().any(|o| o == n))
            .count();
    }
    app.home = tree::build(&m.inv, &app.disks, &x);
    if app.has_home() {
        app.step = Step::Start;
    }
    if app.disks.is_empty() && app.arrays.is_empty() {
        return Err("no disks found (see bp disk ls)".into());
    }
    Ok(app)
}

/// Run the plan's bp commands one by one; Some(exit code) when bp configure is done,
/// None after a failure (back to the review).
fn run_plan(app: &mut App, bp: &str) -> Option<u8> {
    let cmds = app.commands();
    for (i, cmd) in cmds.iter().enumerate().skip(app.ran) {
        println!(
            "\n$ bp {}",
            cmd.iter()
                .map(|a| crate::plan::quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let ok = std::process::Command::new(bp)
            .args(cmd)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!(
                "\nbp configure: stopped at command {} of {}. Press Enter to go back (the {} before it won't run again).",
                i + 1,
                cmds.len(),
                app.ran
            );
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            app.message = Some(format!(
                "command {} failed (see the output above it); fix it here or quit; {} already ran",
                i + 1,
                app.ran
            ));
            return None;
        }
        app.ran = i + 1;
    }
    println!("\nbp configure: done ({} commands). See bp ls.", cmds.len());
    Some(0)
}

/// What the box-wide entries (import a pool, start md arrays, unlock LUKS) offer on a
/// spare disk that holds that kind of thing.
fn spare_globals(h: &Home, d: &DiskView) -> Vec<Item> {
    let st = d.state.to_lowercase();
    h.global
        .iter()
        .filter(|(_, label, _)| {
            let l = label.to_lowercase();
            (l.starts_with("import") && st.contains("zfs"))
                || (l.starts_with("start md") && st.contains("raid"))
                || (l.starts_with("unlock") && (st.contains("luks") || st.contains("crypt")))
        })
        .cloned()
        .collect()
}

/// Measure a Btrfs target's snapshot sizes in the background (`bp snapshot ls btrfs T
/// --sizes`, which reads every file): the screen stays usable meanwhile.
fn measure_sizes(bp: &str, target: String) -> std::sync::mpsc::Receiver<Sizes> {
    let (tx, rx) = std::sync::mpsc::channel();
    let bp = bp.to_string();
    std::thread::spawn(move || {
        let out = std::process::Command::new(&bp)
            .args([
                "--json",
                "--no-input",
                "snapshot",
                "ls",
                "btrfs",
                &target,
                "--sizes",
            ])
            .stderr(std::process::Stdio::null())
            .output();
        let mut sizes = vec![];
        if let Ok(o) = out {
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) {
                for s in v["snapshots"].as_array().into_iter().flatten() {
                    if let (Some(n), Some(u)) = (s["name"].as_str(), s["used"].as_u64()) {
                        sizes.push((n.to_string(), u));
                    }
                }
            }
        }
        let _ = tx.send((target, sizes));
    });
    rx
}

/// Read the jobs' states again in the background, often (2 s) while one runs or the
/// jobs window is open, else every 20 s (a timer may start one), and show them
/// without touching the cursor. A job that ended since says so on the bottom line.
fn poll_jobs(app: &mut App, env: &Env) {
    if let Some(rx) = &app.job_poll {
        match rx.try_recv() {
            Ok(states) => {
                app.job_poll = None;
                apply_job_states(app, &states);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(_) => app.job_poll = None,
        }
    }
    if app.home.scheds.is_empty() {
        return;
    }
    let busy = matches!(app.screen, Screen::Jobs { .. })
        || app.home.scheds.iter().any(|s| s.running.is_some());
    let every = std::time::Duration::from_secs(if busy { 2 } else { 20 });
    if app.job_polled.is_some_and(|t| t.elapsed() < every) {
        return;
    }
    app.job_polled = Some(std::time::Instant::now());
    app.job_poll = Some(read_job_states(env.bp));
}

/// Take fresh states; name the jobs that stopped running since.
fn apply_job_states(app: &mut App, states: &JobStates) {
    let mut ended = vec![];
    for s in &app.home.scheds {
        if s.running.is_some() {
            if let Some(j) = states.get(&s.id).filter(|j| j.running.is_none()) {
                let r = match j.result.as_str() {
                    "success" | "" => "ok".to_string(),
                    r => r.to_string(),
                };
                ended.push(format!("{} finished: {r}", s.id));
            }
        }
    }
    tree::set_job_states(&mut app.home, states);
    if !ended.is_empty() {
        app.message = Some(ended.join(" · "));
    }
}

/// `bp --json schedule ls` in a thread: the same states `bp schedule ls` shows.
fn read_job_states(bp: &str) -> std::sync::mpsc::Receiver<JobStates> {
    let (tx, rx) = std::sync::mpsc::channel();
    let bp = bp.to_string();
    std::thread::spawn(move || {
        let out = std::process::Command::new(&bp)
            .args(["--json", "--no-input", "schedule", "ls"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output();
        let states = out
            .ok()
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
            .map(|v| job_states_of(&v))
            .unwrap_or_default();
        let _ = tx.send(states);
    });
    rx
}

/// The states in `bp --json schedule ls` output.
pub fn job_states_of(v: &serde_json::Value) -> JobStates {
    let mut m = JobStates::new();
    for r in v["schedules"].as_array().into_iter().flatten() {
        let Some(id) = r["id"].as_str() else {
            continue;
        };
        m.insert(
            id.to_string(),
            super::schedule::JobState {
                next: r["next"].as_i64(),
                last: r["last"].as_i64(),
                result: r["result"].as_str().unwrap_or("").to_string(),
                running: r["running"].as_i64(),
                progress: r["progress"].as_str().map(String::from),
            },
        );
    }
    m
}

/// Put measured snapshot sizes into the rows of that target.
fn set_sizes(h: &mut Home, target: &str, sizes: &[(String, u64)]) {
    for a in &mut h.arrays {
        let mut inside = false;
        for r in &mut a.snaps {
            if r.heading {
                inside = r.name == target;
                if inside {
                    let total: u64 = sizes.iter().map(|x| x.1).sum();
                    if !sizes.is_empty() {
                        r.bytes = Some(total);
                        r.used = size(total);
                    }
                }
                continue;
            }
            if inside {
                if let Some((_, b)) = sizes.iter().find(|(n, _)| *n == r.name) {
                    r.bytes = Some(*b);
                    r.used = size(*b);
                }
            }
        }
    }
}

/// Run the screens until the user quits, saves, or a command needs the terminal.
/// Checking and running bp commands happen here, with the screen up.
fn tui(app: &mut App, has: &dyn Fn(&str) -> bool, env: &Env) -> Result<Outcome, String> {
    let mut term = ratatui::init();
    // Coming back after a bp command ran on the plain screen: draw everything again.
    term.clear().map_err(|e| e.to_string())?;
    let res = (|| loop {
        if let Some(j) = &mut app.job {
            if j.poll() && j.done.is_some() {
                finished(app, env)?;
            }
        }
        if let Some(t) = app.want_sizes.take() {
            app.sizes = Some(measure_sizes(env.bp, t));
        }
        poll_jobs(app, env);
        if let Some(rx) = &app.sizes {
            if let Ok((t, sizes)) = rx.try_recv() {
                app.sizes = None;
                set_sizes(&mut app.home, &t, &sizes);
            }
        }
        // The title of the entry picked lasts through its submenu or input only.
        if app.menu.is_none() && app.input.is_none() && app.want.is_none() {
            app.want_title.clear();
        }
        term.draw(|f| ui::draw(f, app)).map_err(|e| e.to_string())?;
        if let Some((what, cmds)) = app.want.take() {
            let previews = cmds.iter().map(|c| runner::preview(env.bp, c)).collect();
            app.message = None;
            app.confirm = Some(runner::Confirm {
                what,
                previews,
                asks: std::mem::take(&mut app.want_asks),
                title: std::mem::take(&mut app.want_title),
                default_yes: app.want_no.is_some(),
                on_no: app.want_no.take(),
                ..Default::default()
            });
            // Keys typed while bp was checking were meant for the screen before: drop
            // them, so none of them answers the window.
            while event::poll(std::time::Duration::ZERO).unwrap_or(false) {
                let _ = event::read();
            }
            continue;
        }
        let running = app.job.as_ref().is_some_and(|j| j.done.is_none());
        let wait = std::time::Duration::from_millis(if running { 100 } else { 1000 });
        if !event::poll(wait).map_err(|e| e.to_string())? {
            continue;
        }
        let Event::Key(k) = event::read().map_err(|e| e.to_string())? else {
            continue;
        };
        match app.key(k, has) {
            None => {}
            Some(Outcome::Start(what, cmds)) => {
                let mut flags = vec!["--yes".to_string(), "--no-input".into()];
                if env.c.exec.dry_run {
                    flags.push("-n".into());
                }
                app.wizard_job = std::mem::take(&mut app.wizard_confirm);
                app.watch = app.show_job;
                app.message = Some(format!("running: {what} · l shows its output"));
                app.job = Some(runner::Job::start(env.bp, what, cmds, flags));
            }
            Some(Outcome::Run) => {
                let cmds: Vec<Vec<String>> = app.commands().into_iter().skip(app.ran).collect();
                if cmds.iter().any(|c| runner::needs_tty(c)) {
                    return Ok(Outcome::Run);
                }
                // The same window as any action: bp checks the plan, shows what it
                // erases, asks y (or the typed name), then runs it with --yes.
                app.wizard_confirm = true;
                app.want = Some((format!("set up {}", app.name), cmds));
            }
            Some(o) => return Ok(o),
        }
    })();
    ratatui::restore();
    res
}

#[cfg(test)]
mod tests;
