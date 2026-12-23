use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::*;

const T: u64 = 1_000_000_000_000;

fn disk(name: &str, size: u64, why: Option<&str>) -> DiskRow {
    DiskRow {
        name: name.into(),
        path: format!("/dev/disk/by-id/ata-X_{name}"),
        size,
        kind: "hdd".into(),
        model: "X".into(),
        serial: name.to_uppercase(),
        why: why.map(String::from),
        keep: None,
        mounted: None,
    }
}

fn all(_: &str) -> bool {
    true
}

fn app() -> App {
    let mut a = App::new(vec![
        disk("sdb", 4 * T, None),
        disk("sdc", 4 * T, None),
        disk("sdd", 4 * T, None),
        disk("sda", T, Some("this box's system (/)")),
    ]);
    a.taken = vec!["/srv/used".into()];
    a
}

fn press(a: &mut App, code: KeyCode) -> Option<Outcome> {
    a.key(KeyEvent::new(code, KeyModifiers::NONE), &all)
}

fn ctrl_n(a: &mut App) -> Option<Outcome> {
    a.key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &all,
    )
}

fn typ(a: &mut App, s: &str) {
    for c in s.chars() {
        press(a, KeyCode::Char(c));
    }
}

fn screen(a: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
    t.draw(|f| ui::draw(f, a)).unwrap();
    let buf = t.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// Tick the first three disks and go to the layout screen.
fn to_layout(a: &mut App) {
    for _ in 0..3 {
        press(a, KeyCode::Char(' '));
        press(a, KeyCode::Down);
    }
    press(a, KeyCode::Enter);
}

#[test]
fn layouts_fit_the_disks() {
    let l = layouts(&[4 * T, 4 * T, 4 * T], &all);
    let names: Vec<&str> = l.iter().map(|l| l.label.as_str()).collect();
    assert!(names.contains(&"ZFS raidz1"));
    assert!(
        !names.contains(&"ZFS raidz2"),
        "raidz2 needs 4 disks: {names:?}"
    );
    assert!(names.contains(&"md RAID 5 + LVM"));
    assert!(!names.iter().any(|n| n.contains("RAID 10")));
    let rz = l.iter().find(|l| l.label == "ZFS raidz1").unwrap();
    assert_eq!((rz.usable, rz.fail), (8 * T, 1));
    // Layouts this box lacks a tool for come last, with what they need; Enter on one
    // says what to install instead of going on.
    let no_zfs = layouts(&[T, T], &|p| p != "zpool");
    let z = no_zfs.iter().position(|l| l.kind == Kind::Zfs).unwrap();
    assert_eq!(no_zfs[z].needs, ["zpool"]);
    assert!(no_zfs[..z].iter().all(|l| l.ok()));
    assert!(no_zfs[z..].iter().all(|l| !l.ok()));
    let mut a = app();
    a.disks.truncate(2);
    a.picked.truncate(2);
    a.layouts = no_zfs.clone();
    a.layout = z;
    a.step = Step::Layout;
    let s = screen(&a);
    if std::env::var_os("BP_SHOW").is_some() {
        println!("{s}");
    }
    assert!(
        s.contains("needs zfsutils-linux: sudo apt install zfsutils-linux"),
        "{s}"
    );
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Layout);
    assert!(
        a.message
            .as_deref()
            .unwrap()
            .contains("ZFS mirror: needs zfsutils-linux")
    );
    // Too few disks: the common bigger layouts are listed dimmed, saying so.
    let one = layouts(&[T], &all);
    let m = one.iter().find(|l| l.label == "ZFS mirror").unwrap();
    assert!(
        !m.ok() && m.why.contains("needs 2+ disks (1 picked)"),
        "{m:?}"
    );
    // Nothing installed that fits: the layouts show, dimmed, and the message says
    // what one would need.
    let mut b = App::new(vec![disk("sdb", T, None)]);
    press(&mut b, KeyCode::Char(' '));
    b.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &|_| {
        false
    });
    assert_eq!(b.step, Step::Layout);
    assert!(b.layouts.iter().all(|l| !l.ok()));
    assert!(
        b.message.as_deref().unwrap().contains("needs"),
        "{:?}",
        b.message
    );
    // One disk: plain filesystems too.
    assert!(
        layouts(&[T], &all)
            .iter()
            .any(|l| l.label == "XFS on one disk")
    );
}

#[test]
fn disks_in_use_cant_be_picked() {
    let mut a = app();
    a.cursor = 3;
    press(&mut a, KeyCode::Char(' '));
    assert!(!a.picked[3]);
    assert!(a.message.as_deref().unwrap().contains("system"));
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Disks, "nothing picked");
    let s = screen(&a);
    assert!(s.contains("step 1 of 6: Disks"));
    assert!(s.contains("this box's system (/)"));
}

#[test]
fn zfs_raidz1_walkthrough_makes_the_commands() {
    let mut a = app();
    to_layout(&mut a);
    assert_eq!(a.step, Step::Layout);
    let i = a
        .layouts
        .iter()
        .position(|l| l.label == "ZFS raidz1")
        .unwrap();
    a.layout = i;
    assert!(screen(&a).contains("ZFS raidz1"));
    press(&mut a, KeyCode::Enter);
    assert_eq!((a.name.as_str(), a.mount.as_str()), ("tank", "/srv/tank"));
    typ(&mut a, "2");
    assert_eq!(a.mount, "/srv/tank2", "mount follows the name");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Volumes);
    // Add a second dataset with its own mount.
    a.key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &all,
    );
    press(&mut a, KeyCode::Tab);
    typ(&mut a, "/srv/media");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Char(' ')); // check off
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Review);
    let c: Vec<String> = a.commands().iter().map(|c| c.join(" ")).collect();
    assert_eq!(
        c,
        [
            "zfs pool create tank2 raidz1 /dev/disk/by-id/ata-X_sdb /dev/disk/by-id/ata-X_sdc /dev/disk/by-id/ata-X_sdd -m /srv/tank2",
            "zfs dataset create tank2/data",
            "zfs dataset create tank2/vol2 -m /srv/media",
            "schedule add scrub-tank2 --task scrub --when monthly --target tank2",
            "schedule add snap-tank2 --task snapshot --when daily --backend zfs --target tank2 -r --keep-daily 7",
        ]
    );
    let s = screen(&a);
    assert!(s.contains("# ==== ZFS raidz1 tank2 (3 disks) ===="));
    assert!(a.script().contains("\nbp zfs pool create tank2 raidz1 "));
    assert!(matches!(press(&mut a, KeyCode::Enter), Some(Outcome::Run)));
}

#[test]
fn md_lvm_asks_sizes_and_checks_mounts() {
    let mut a = app();
    to_layout(&mut a);
    a.layout = a
        .layouts
        .iter()
        .position(|l| l.label == "md RAID 5 + LVM")
        .unwrap();
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Right);
    assert_eq!(a.fs, "ext4");
    press(&mut a, KeyCode::Enter);
    assert!(a.sized());
    // A mount point that is taken is refused with the reason.
    press(&mut a, KeyCode::Tab);
    press(&mut a, KeyCode::Tab);
    for _ in 0.."/srv/data".len() {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "/srv/used");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Volumes);
    assert!(a.message.as_deref().unwrap().contains("already in use"));
    assert!(screen(&a).contains("already in use"));
    for _ in 0..4 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "files");
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Enter);
    let c: Vec<String> = a.commands().iter().map(|c| c.join(" ")).collect();
    assert_eq!(
        c[0],
        "mdadm create data --level 5 /dev/disk/by-id/ata-X_sdb /dev/disk/by-id/ata-X_sdc /dev/disk/by-id/ata-X_sdd"
    );
    assert_eq!(c[1], "lvm vg create data /dev/md/data");
    assert_eq!(
        c[2],
        "lvm lv create data data --size 100%FREE --fs ext4 --mount /srv/files"
    );
    assert!(
        !c.iter().any(|c| c.contains("snapshot")),
        "no snapshots on LVM"
    );
}

#[test]
fn esc_goes_back_and_q_quits_outside_text() {
    let mut a = app();
    to_layout(&mut a);
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.step, Step::Disks);
    assert!(matches!(
        press(&mut a, KeyCode::Char('q')),
        Some(Outcome::Quit)
    ));
    // In a text field q is a letter.
    let mut a = app();
    to_layout(&mut a);
    press(&mut a, KeyCode::Enter);
    assert!(press(&mut a, KeyCode::Char('q')).is_none());
    assert!(a.name.ends_with('q'));
}

#[test]
fn dry_run_saves_instead_of_running() {
    let mut a = app();
    a.dry_run = true;
    to_layout(&mut a);
    for _ in 0..4 {
        press(&mut a, KeyCode::Enter);
    }
    assert_eq!(a.step, Step::Review);
    assert!(press(&mut a, KeyCode::Enter).is_none());
    assert!(a.message.as_deref().unwrap().contains("dry run"));
    press(&mut a, KeyCode::Char('s'));
    assert!(a.saving.is_some());
    assert!(matches!(press(&mut a, KeyCode::Enter), Some(Outcome::Save(p)) if p.ends_with(".sh")));
}

#[test]
fn small_terminal_gets_a_message() {
    let a = app();
    let mut t = Terminal::new(TestBackend::new(60, 20)).unwrap();
    t.draw(|f| ui::draw(f, &a)).unwrap();
    let buf = t.backend().buffer().clone();
    let text: String = buf.content().iter().map(|c| c.symbol()).collect();
    assert!(text.contains("needs at least 80x24"));
}

fn pick(a: &mut App, label: &str) {
    to_layout(a);
    a.layout = a
        .layouts
        .iter()
        .position(|l| l.label == label)
        .unwrap_or_else(|| {
            panic!(
                "{label} in {:?}",
                a.layouts.iter().map(|l| &l.label).collect::<Vec<_>>()
            )
        });
    press(a, KeyCode::Enter);
}

fn cmds(a: &App) -> Vec<String> {
    a.commands().iter().map(|c| c.join(" ")).collect()
}

#[test]
fn mergerfs_snapraid_puts_parity_on_the_largest_disk() {
    let mut a = App::new(vec![
        disk("sdb", 4 * T, None),
        disk("sdc", 8 * T, None),
        disk("sdd", 2 * T, None),
    ]);
    a.taken = vec!["/mnt/disk1".into()];
    pick(&mut a, "mergerfs + SnapRAID");
    let l = a.current().unwrap();
    assert_eq!((l.usable, l.fail), (6 * T, 1));
    assert_eq!(a.name, "storage");
    assert_eq!(a.fields(), 2, "no encryption for this layout");
    assert!(screen(&a).contains("Parity on sdc, data on sdb, sdd"));
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules, "no volumes step");
    press(&mut a, KeyCode::Enter);
    assert_eq!(
        cmds(&a),
        [
            "disk format /dev/disk/by-id/ata-X_sdb --mount /mnt/disk2",
            "disk format /dev/disk/by-id/ata-X_sdd --mount /mnt/disk3",
            "disk format /dev/disk/by-id/ata-X_sdc --mount /mnt/parity1",
            "snapraid init --data /mnt/disk2 /mnt/disk3 --parity /mnt/parity1",
            "mergerfs create /srv/storage /mnt/disk2 /mnt/disk3",
            "snapraid sync",
            "schedule add sync-storage --task snapraid-sync --when *-*-* 03:00",
            "schedule add scrub-storage --task snapraid-scrub --when Sun 05:00",
            "schedule add check-storage --task check --when daily --target storage",
        ]
    );
}

#[test]
fn encryption_with_a_new_key_under_each_zfs_disk() {
    let mut a = app();
    pick(&mut a, "ZFS mirror");
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Down);
    assert_eq!(a.field, 2);
    press(&mut a, KeyCode::Char(' '));
    assert!(screen(&a).contains("LUKS, key file: unlocks at boot"));
    for _ in 0..3 {
        press(&mut a, KeyCode::Enter);
    }
    let c = cmds(&a);
    assert_eq!(c[0], "luks key create tank");
    assert_eq!(
        c[1],
        "luks format /dev/disk/by-id/ata-X_sdb --name tank-1 --key tank"
    );
    assert_eq!(
        c[3],
        "luks format /dev/disk/by-id/ata-X_sdd --name tank-3 --key tank"
    );
    assert!(c[4].starts_with(
        "zfs pool create tank mirror /dev/mapper/tank-1 /dev/mapper/tank-2 /dev/mapper/tank-3 "
    ));
}

#[test]
fn encryption_on_the_md_array_with_an_existing_passphrase_key() {
    let mut a = app();
    a.keys = vec!["data".into()];
    pick(&mut a, "md RAID 5 + Btrfs");
    a.field = 2;
    press(&mut a, KeyCode::Right);
    press(&mut a, KeyCode::Right);
    assert_eq!(a.enc, 2);
    for _ in 0..3 {
        press(&mut a, KeyCode::Enter);
    }
    let c = cmds(&a);
    assert!(
        c[0].starts_with("mdadm create data --level 5 "),
        "key exists, not made: {c:?}"
    );
    assert_eq!(
        c[1],
        "luks format /dev/md/data --name data_crypt --key data"
    );
    assert_eq!(
        c[2],
        "btrfs create /dev/mapper/data_crypt -L data --mount /srv/data"
    );
}

#[test]
fn add_to_an_existing_pool() {
    let mut a = app();
    a.arrays = vec![
        Existing {
            name: "tank".into(),
            kind: Kind::Zfs,
            label: "ZFS pool".into(),
            mount: "/tank".into(),
            vols: vec!["media".into()],
        },
        Existing {
            name: "data".into(),
            kind: Kind::Md,
            label: "md array".into(),
            mount: String::new(),
            vols: vec![],
        },
    ];
    a.sched_ids = vec!["nightly".into()];
    a.sched_have = vec![("scrub".into(), "tank".into())];
    a.step = Step::Start;
    let s = screen(&a);
    assert!(s.contains("tank") && s.contains("VOLUME"), "{s}");
    assert!(s.contains("Ctrl+N new"), "{s}");
    // Ctrl+N on a volume of tank: a new volume in tank.
    a.gcol = Col::Vol;
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Volumes);
    assert!(screen(&a).contains("It has: media"));
    a.key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &all,
    );
    for _ in 0..4 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "media");
    press(&mut a, KeyCode::Enter);
    assert!(
        a.message
            .as_deref()
            .unwrap()
            .contains("already has a volume media")
    );
    for _ in 0..5 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "docs");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules);
    let ids: Vec<&str> = a.scheds.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(
        ids,
        ["check-tank", "snap-tank"],
        "scrub of tank exists already"
    );
    press(&mut a, KeyCode::Enter);
    assert_eq!(
        cmds(&a),
        [
            "zfs dataset create tank/docs",
            "schedule add check-tank --task check --when daily --target tank",
            "schedule add snap-tank --task snapshot --when daily --backend zfs --target tank -r --keep-daily 7",
        ]
    );
    assert!(screen(&a).contains("# ==== Add to tank (ZFS pool) ===="));
    // Esc walks back to the start screen.
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.step, Step::Start);
    // An md array takes no volumes: Ctrl+N there says why; on its JOBS, a new job.
    let g = a.grid();
    a.row = g.first_row(1);
    a.gcol = Col::Vol;
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Start);
    assert!(
        a.message.as_deref().unwrap().contains("no volumes"),
        "{:?}",
        a.message
    );
    a.gcol = Col::Jobs;
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Schedules);
    let ids: Vec<&str> = a.scheds.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["scrub-data", "check-data"]);
}

#[test]
fn formatted_disks_are_pooled_as_they_are() {
    let mut kept = disk("sdc", 8 * T, None);
    kept.keep = Some("xfs".into());
    kept.mounted = Some("/srv/media1".into());
    let mut unmounted = disk("sdd", 4 * T, None);
    unmounted.keep = Some("ext4".into());
    let mut a = App::new(vec![disk("sdb", 8 * T, None), kept, unmounted]);
    assert!(screen(&a).contains("xfs at /srv/media1, kept: pool only"));
    to_layout(&mut a);
    assert!(
        a.layouts
            .iter()
            .all(|l| l.ok() == (l.kind == Kind::Pooled && l.why.is_empty())),
        "only pooling keeps files"
    );
    let x = a.layouts.iter().find(|l| l.kind == Kind::Zfs).unwrap();
    assert!(x.why.contains("would erase the files on sdc, sdd"), "{x:?}");
    press(&mut a, KeyCode::Enter);
    let s = screen(&a);
    assert!(
        s.contains("Parity on sdb, data on sdc, sdd"),
        "parity on the empty disk:\n{s}"
    );
    assert!(s.contains("Kept as they are, with their files: sdc, sdd"));
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Enter);
    let c = cmds(&a);
    assert_eq!(c[0], "disk mount /dev/disk/by-id/ata-X_sdd /mnt/disk1");
    assert_eq!(
        c[1],
        "disk format /dev/disk/by-id/ata-X_sdb --mount /mnt/parity1"
    );
    assert_eq!(
        c[2],
        "snapraid init --data /srv/media1 /mnt/disk1 --parity /mnt/parity1"
    );
    assert_eq!(c[3], "mergerfs create /srv/storage /srv/media1 /mnt/disk1");
    // Only kept disks and no pooling tools: a clear message.
    let mut only = disk("sde", T, None);
    only.keep = Some("xfs".into());
    let mut b = App::new(vec![only]);
    press(&mut b, KeyCode::Char(' '));
    press(&mut b, KeyCode::Enter);
    assert_eq!(b.step, Step::Layout);
    assert!(b.layouts.iter().all(|l| !l.ok()));
    assert!(
        b.message
            .as_deref()
            .unwrap()
            .contains("would erase the files on sde"),
        "{:?}",
        b.message
    );
}

/// What the screen loop does after a question: dry-run each command (faked here: each
/// works, and erases data when `word` is given). Returns the commands.
fn checked(a: &mut App, word: Option<&str>) -> Vec<String> {
    let (what, cmds) = a.want.take().expect("commands to check");
    a.confirm = Some(super::runner::Confirm {
        what,
        previews: cmds
            .iter()
            .map(|c| super::runner::Preview {
                cmd: c.clone(),
                text: vec!["what it does".into()],
                ok: true,
                word: word.map(String::from),
                tty: false,
            })
            .collect(),
        asks: std::mem::take(&mut a.want_asks),
        title: std::mem::take(&mut a.want_title),
        default_yes: a.want_no.is_some(),
        on_no: a.want_no.take(),
        ..Default::default()
    });
    cmds.iter().map(|c| c.join(" ")).collect()
}

/// Types an answer into the confirm window and presses Enter.
fn answer(a: &mut App, text: &str) -> Option<Outcome> {
    for c in text.chars() {
        assert!(key(a, KeyCode::Char(c)).is_none());
    }
    key(a, KeyCode::Enter)
}

fn key(a: &mut App, c: KeyCode) -> Option<Outcome> {
    a.key(KeyEvent::new(c, KeyModifiers::NONE), &all)
}

fn mixed_app() -> App {
    let (inv, disks, x) = tree::tests::mixed();
    let home = tree::build(&inv, &disks, &x);
    let mut a = App::new(disks);
    a.arrays = inv.arrays.iter().map(existing).collect();
    a.home = home;
    a.step = Step::Start;
    a
}

/// Btrfs rollback: "Snapshot current data before rolling back?"
/// with Enter = yes; no leads to the data question with Enter = no.
#[test]
fn btrfs_rollback_saves_the_current_data_unless_told_not_to() {
    let mut a = mixed_app();
    let roll = a
        .home
        .arrays
        .iter()
        .flat_map(|x| x.snaps.iter())
        .find(|r| r.name == "c")
        .and_then(|r| r.actions.iter().find(|i| i.0 == 'b'))
        .map(|i| i.2.clone())
        .expect("c's roll back");
    a.act(roll.clone());
    assert_eq!(checked(&mut a, None), ["snapshot rollback btrfs /backup@c"]);
    let s = tall(&a);
    assert!(s.contains("Snapshot Rollback"), "{s}");
    assert!(
        s.contains("Snapshot current data before rolling back?"),
        "{s}"
    );
    assert!(s.contains("Confirm [YES|no]:"), "{s}");
    // Enter alone: yes, it runs (the current data saved first).
    assert!(matches!(
        key(&mut a, KeyCode::Enter),
        Some(Outcome::Start(..))
    ));
    // no: the other command, and its own question, where Enter alone is no.
    a.act(roll.clone());
    checked(&mut a, None);
    assert!(answer(&mut a, "no").is_none());
    assert_eq!(
        checked(&mut a, Some("/backup")),
        ["snapshot rollback btrfs /backup@c --discard-current"]
    );
    a.confirm.as_mut().unwrap().previews[0].word = None;
    let s = tall(&a);
    assert!(s.contains("Destroy data since c snapshot?"), "{s}");
    assert!(s.contains("Confirm [destroy|NO]:"), "{s}");
    assert!(key(&mut a, KeyCode::Enter).is_none());
    assert_eq!(a.message.as_deref(), Some("cancelled; nothing ran"));
    a.act(roll);
    checked(&mut a, None);
    answer(&mut a, "no");
    checked(&mut a, None);
    // A "Destroy" question takes the word destroy; yes is asked again.
    assert!(answer(&mut a, "yes").is_none());
    assert!(a.confirm.is_some());
    assert!(matches!(
        answer(&mut a, "destroy"),
        Some(Outcome::Start(..))
    ));
}

fn tall(a: &App) -> String {
    let mut t = Terminal::new(TestBackend::new(100, 44)).unwrap();
    t.draw(|f| ui::draw(f, a)).unwrap();
    let buf = t.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    if std::env::var_os("BP_SHOW").is_some() {
        println!("{out}");
    }
    out
}

fn labels(a: &App) -> Vec<String> {
    a.menu
        .as_ref()
        .unwrap()
        .1
        .iter()
        .map(|i| i.1.clone())
        .collect()
}

#[test]
fn main_screen_table_details_and_actions() {
    let mut a = mixed_app();
    let s = tall(&a);
    // One table: arrays as blocks, disks left, volumes right, snapshot and job counts.
    assert!(
        s.contains("ARRAY") && s.contains("SNAPS") && s.contains("JOBS"),
        "{s}"
    );
    assert!(s.contains("✗ data") && s.contains("FAULTY"), "{s}");
    assert!(s.contains("! tank"), "tank has no scrub or check job: {s}");
    assert!(
        s.contains("mergerfs+SnapRAID") && s.contains("parity"),
        "{s}"
    );
    assert!(s.contains("spare") && s.contains("blank"), "{s}");
    assert!(s.contains("✗ 1 problem"), "{s}");
    // Details: the array, its disk count with states, the warning with the fix.
    assert!(
        s.contains(" Details ") && s.contains("tank · ZFS raidz1"),
        "{s}"
    );
    assert!(s.contains("3 disks, all ok"), "{s}");
    assert!(s.contains("no scrub job for tank"), "{s}");
    // → disks, ↓ to sde (in data): its problem and data's disk count.
    press(&mut a, KeyCode::Right);
    assert_eq!(a.gcol, Col::Disk);
    for _ in 0..4 {
        press(&mut a, KeyCode::Down);
    }
    let s = tall(&a);
    assert!(s.contains("sde · disk in data"), "{s}");
    assert!(s.contains("data has 4 disks: 3 ok, 1 faulty"), "{s}");
    assert!(
        !s.contains("no scrub job for data"),
        "a disk shows only problems: {s}"
    );
    // Enter: its menu, only what applies; remove asks first (dry run, then y).
    press(&mut a, KeyCode::Enter);
    assert_eq!(labels(&a), ["Remove From Array", "Replace"]);
    press(&mut a, KeyCode::Enter);
    assert_eq!(checked(&mut a, None), ["mdadm remove data sde"]);
    assert!(matches!(answer(&mut a, "yes"), Some(Outcome::Start(..))));
    // → volumes: the same row's volume, @old (not mounted: no snapshots).
    press(&mut a, KeyCode::Right);
    assert_eq!(a.gcol, Col::Vol);
    let s = tall(&a);
    assert!(s.contains("@old · Btrfs subvolume in data"), "{s}");
    assert!(s.contains("snapshots: not on this kind of volume"), "{s}");
    // ↑ to tank's media, → SNAPS: Enter opens its snapshots with their sizes.
    press(&mut a, KeyCode::Up);
    press(&mut a, KeyCode::Up);
    press(&mut a, KeyCode::Up);
    press(&mut a, KeyCode::Right);
    assert_eq!(a.gcol, Col::Snaps);
    press(&mut a, KeyCode::Enter);
    assert!(matches!(a.screen, Screen::Snaps { .. }));
    let s = tall(&a);
    assert!(
        s.contains("tank/media › snapshots") && s.contains("1.0M"),
        "{s}"
    );
    assert!(
        s.contains("3.0M in all"),
        "the dataset's usedbysnapshots: {s}"
    );
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    assert_eq!(labels(&a), ["Roll Back", "Clone", "Destroy Snapshot"]);
    assert!(
        tall(&a).contains("b  [base]"),
        "the newest ZFS snapshot is the base"
    );
    // Rolling back past b: y to the rollback, then y to destroying b; only then it
    // runs. The window's title is just what it is.
    press(&mut a, KeyCode::Enter);
    assert_eq!(
        checked(&mut a, Some("tank/media")),
        ["snapshot rollback zfs tank/media@a --destroy-newer"]
    );
    let s = tall(&a);
    assert!(s.contains("Snapshot Rollback"), "{s}");
    assert!(s.contains("Destroy data since b snapshot? (1 of 2)"), "{s}");
    assert!(s.contains("Confirm [destroy|NO]:"), "{s}");
    assert!(
        !s.contains("Type tank/media"),
        "destroy to each question: {s}"
    );
    assert!(answer(&mut a, "destroy").is_none());
    let s = tall(&a);
    assert!(s.contains("Destroy b snapshot? (2 of 2)"), "{s}");
    assert!(matches!(
        answer(&mut a, "destroy"),
        Some(Outcome::Start(..))
    ));
    // n at any question: nothing runs.
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Enter);
    checked(&mut a, None);
    assert!(answer(&mut a, "destroy").is_none());
    // yes isn't destroy: asked again; Enter alone is no.
    assert!(answer(&mut a, "yes").is_none());
    assert!(a.confirm.as_ref().is_some_and(|c| c.typed.is_empty()));
    assert!(key(&mut a, KeyCode::Enter).is_none());
    assert!(a.confirm.is_none());
    assert_eq!(a.message.as_deref(), Some("cancelled; nothing ran"));
    press(&mut a, KeyCode::Up);
    press(&mut a, KeyCode::Down);
    press(&mut a, KeyCode::Enter);
    press(&mut a, KeyCode::Esc);
    assert!(tall(&a).contains("also destroys the 1 newer"));
    ctrl_n(&mut a);
    assert_eq!(checked(&mut a, None), ["snapshot create zfs tank/media"]);
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.screen, Screen::Main);
    // → JOBS: Enter lists the jobs covering tank/media; a shows all of them.
    press(&mut a, KeyCode::Right);
    assert_eq!(a.gcol, Col::Jobs);
    press(&mut a, KeyCode::Enter);
    let s = tall(&a);
    assert!(
        s.contains("tank/media › jobs") && s.contains("snap-media"),
        "{s}"
    );
    assert!(!s.contains("snapraid-sync"), "{s}");
    press(&mut a, KeyCode::Char('a'));
    assert!(tall(&a).contains("snapraid-sync"));
    press(&mut a, KeyCode::Enter);
    assert_eq!(labels(&a), ["Run Now", "Show Output", "Remove Job"]);
    let s = tall(&a);
    assert!(
        s.contains("Job Options") && s.contains("Ctrl+R") && s.contains("Del"),
        "{s}"
    );
    // Delete in the menu: removing the job, after its confirmation.
    a.key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE), &all);
    assert!(a.menu.is_none());
    let what = a.want.as_ref().map(|w| w.0.clone()).unwrap_or_default();
    assert!(what.contains("Remove job"), "{what}");
    assert!(checked(&mut a, None)[0].starts_with("schedule rm "));
    press(&mut a, KeyCode::Esc);
    // Ctrl+R on the job's row itself: run it now (asks first).
    a.key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        &all,
    );
    let run = checked(&mut a, None);
    assert!(
        run[0].starts_with("schedule run ") && run[0].ends_with(" --no-wait"),
        "{run:?}"
    );
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Esc);
    // Ctrl+N on JOBS: the schedules form for tank, the missing jobs filled in.
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Schedules);
    let ids: Vec<&str> = a.scheds.iter().map(|s| s.id.as_str()).collect();
    assert!(
        ids.contains(&"scrub-tank") && ids.contains(&"check-tank"),
        "{ids:?}"
    );
    assert!(tall(&a).contains("Add to tank: Schedules"));
    press(&mut a, KeyCode::Esc);
    assert_eq!(a.step, Step::Start);
    // The spare block: Ctrl+N on the blank disk starts a new array with it ticked.
    press(&mut a, KeyCode::End);
    press(&mut a, KeyCode::Right);
    press(&mut a, KeyCode::Down);
    assert_eq!(a.gcol, Col::Disk);
    let g = a.grid();
    let (b, r) = g.rows[a.focus(&g).0];
    assert_eq!(g.blocks[b].disks[r].name, "sdg");
    press(&mut a, KeyCode::Enter);
    assert!(labels(&a).iter().any(|l| l == "Wipe"), "{:?}", labels(&a));
    assert!(
        labels(&a).iter().any(|l| l.starts_with("Import")),
        "the old pool: {:?}",
        labels(&a)
    );
    press(&mut a, KeyCode::Esc);
    press(&mut a, KeyCode::Up);
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Disks);
    let picked: Vec<&str> = a.picked_disks().iter().map(|d| d.name.as_str()).collect();
    assert_eq!(picked, ["sdf"]);
    assert!(tall(&a).contains("New array · step 1 of 6: Disks"));
}

#[test]
fn a_big_array_scrolls_and_keeps_its_name() {
    // One array with 14 disks: taller than the screen.
    let (mut inv, disks, x) = tree::tests::mixed();
    let tank = inv.arrays.iter_mut().find(|a| a.name == "tank").unwrap();
    if let crate::model::DiskNode::Group { children, .. } = &mut tank.disks[0] {
        let one = children[0].clone();
        for i in 0..11 {
            let mut c = one.clone();
            if let crate::model::DiskNode::Member(m) = &mut c {
                m.disk = Some(format!("sdx{i}"));
                if i == 4 {
                    m.health = crate::model::Health::Faulted;
                    m.state = "FAULTED".into();
                }
            }
            children.push(c);
        }
    }
    let home = tree::build(&inv, &disks, &x);
    let mut a = App::new(disks);
    a.arrays = inv.arrays.iter().map(existing).collect();
    a.home = home;
    a.step = Step::Start;
    press(&mut a, KeyCode::Right);
    for _ in 0..12 {
        press(&mut a, KeyCode::Down);
    }
    let s = screen(&a);
    if std::env::var_os("BP_SHOW").is_some() {
        println!("{s}");
    }
    assert!(s.contains("sdx10"), "{s}");
    assert!(s.contains("tank"), "the name stays in sight: {s}");
    assert!(s.contains("tank has 14 disks: 13 ok, 1 faulted"), "{s}");
}

#[test]
fn schedules_can_be_added_and_edited() {
    let mut a = app();
    a.arrays = vec![Existing {
        name: "tank".into(),
        kind: Kind::Zfs,
        label: "ZFS pool".into(),
        mount: "/tank".into(),
        vols: vec!["media".into()],
    }];
    a.step = Step::Start;
    a.gcol = Col::Vol;
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Volumes);
    a.vols.clear();
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules);
    let n = a.scheds.len();
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    // Ctrl+N: a second snapshot schedule (every task is used, so the first: scrub).
    a.key(ctrl('n'), &all);
    assert_eq!(a.scheds.len(), n + 1);
    assert_eq!(a.col, 1);
    // Space on TASK cycles to snapshot.
    while a.scheds[n].task != "snapshot" {
        press(&mut a, KeyCode::Char(' '));
    }
    assert_eq!(a.scheds[n].id, "snap-tank-2");
    assert_eq!(a.scheds[n].target, "tank");
    // Target: tank/media; when: hourly; keep: 24h 7d.
    press(&mut a, KeyCode::Tab);
    typ(&mut a, "/media");
    press(&mut a, KeyCode::Tab);
    for _ in 0..5 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "hourly");
    press(&mut a, KeyCode::Tab);
    for _ in 0..2 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "24h 7x");
    press(&mut a, KeyCode::Enter);
    assert!(a.message.as_deref().unwrap().contains("keep \"7x\""));
    press(&mut a, KeyCode::Backspace);
    typ(&mut a, "d");
    let s = screen(&a);
    if std::env::var_os("BP_SHOW").is_some() {
        println!("{s}");
    }
    assert!(s.contains("tank/media") && s.contains("24h 7d"), "{s}");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Review);
    let c = cmds(&a);
    assert!(
        c.contains(&"schedule add snap-tank-2 --task snapshot --when hourly --backend zfs --target tank/media -r --keep-hourly 24 --keep-daily 7".to_string()),
        "{c:?}"
    );
    // Back, and Ctrl+D drops it again; a target outside the pool is refused.
    press(&mut a, KeyCode::Esc);
    a.cursor = n;
    a.col = 2;
    for _ in 0..10 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "other");
    press(&mut a, KeyCode::Enter);
    assert!(
        a.message
            .as_deref()
            .unwrap()
            .contains("snapshot target is tank")
    );
    a.key(ctrl('d'), &all);
    assert_eq!(a.scheds.len(), n);
}

#[test]
fn add_the_first_subvolume_to_btrfs_on_md() {
    // The md array with Btrfs on it in the fixture takes volumes.
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
    let host = crate::host::FixtureHost::new(&dir);
    let m = crate::safety::Machine::read(&host);
    let data = m.inv.arrays.iter().find(|a| a.name == "data").unwrap();
    let e = super::existing(data);
    assert_eq!(e.kind, Kind::MdBtrfs);
    assert!(e.takes_volumes());
    let mut a = app();
    a.arrays = vec![Existing {
        name: "data".into(),
        kind: Kind::MdBtrfs,
        label: "md array with Btrfs".into(),
        mount: "/srv/data".into(),
        vols: vec![],
    }];
    a.step = Step::Start;
    assert!(screen(&a).contains("(no volumes)"));
    a.gcol = Col::Vol;
    ctrl_n(&mut a);
    assert_eq!(a.step, Step::Volumes);
    a.key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &all,
    );
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules);
    press(&mut a, KeyCode::Enter);
    assert!(
        cmds(&a)
            .iter()
            .any(|c| c == "btrfs subvolume create data vol1"),
        "{:?}",
        cmds(&a)
    );
}

#[test]
fn a_new_mounted_subvolume_gets_snapshots() {
    let mut a = app();
    a.arrays = vec![Existing {
        name: "backup".into(),
        kind: Kind::Btrfs,
        label: "Btrfs".into(),
        mount: "/backup".into(),
        vols: vec![],
    }];
    // The array's own schedules exist already: only the new volume's is offered.
    a.sched_ids = vec![
        "scrub-backup".into(),
        "check-backup".into(),
        "snap-backup".into(),
    ];
    a.sched_have = vec![
        ("scrub".into(), "backup".into()),
        ("check".into(), "backup".into()),
        ("snapshot".into(), "/backup".into()),
    ];
    a.step = Step::Start;
    a.gcol = Col::Vol;
    ctrl_n(&mut a);
    a.key(
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &all,
    );
    for _ in 0..4 {
        press(&mut a, KeyCode::Backspace);
    }
    typ(&mut a, "photos");
    press(&mut a, KeyCode::Tab);
    typ(&mut a, "/srv/photos");
    press(&mut a, KeyCode::Enter);
    assert_eq!(a.step, Step::Schedules);
    let ids: Vec<&str> = a.scheds.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["snap-photos"]);
    assert_eq!(a.scheds[0].target, "/srv/photos");
}

/// Typing a long name is too much. Whole disks and arrays still take
/// the typed name; a destroy inside an array asks yes/no, naming it and what goes
/// with it.
#[test]
fn destroys_inside_an_array_ask_yes_or_no() {
    let pv = |cmd: &[&str], word: &str, text: &[&str]| super::runner::Preview {
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        text: text.iter().map(|s| s.to_string()).collect(),
        ok: true,
        word: Some(word.into()),
        tty: false,
    };
    let ds = super::runner::Confirm {
        previews: vec![pv(
            &["zfs", "dataset", "destroy", "tank/media", "-r"],
            "tank/media",
            &[
                "  erases: tank/media (3.0G used)",
                "  erases: 2 snapshots, 1 dataset:",
                "  erases:   tank/media/x (dataset, 1.0G)",
            ],
        )],
        ..Default::default()
    };
    assert_eq!(ds.word(), None);
    assert_eq!(ds.yes_word(), "destroy");
    assert_eq!(
        ds.soft_question().as_deref(),
        Some("Destroy tank/media and everything on it? It also destroys 2 snapshots, 1 dataset.")
    );
    let lines = ds.lines().join("\n");
    assert!(!lines.contains("tank/media (3.0G used)"), "{lines}");
    assert!(lines.contains("tank/media/x"), "{lines}");
    let sub = super::runner::Confirm {
        previews: vec![pv(
            &[
                "btrfs",
                "subvolume",
                "delete",
                "better1",
                "better1.pre-rollback-20261222T204226Z",
            ],
            "better1.pre-rollback-20261222T204226Z",
            &["  erases: subvolume better1.pre-rollback-20261222T204226Z and its files"],
        )],
        ..Default::default()
    };
    assert_eq!(
        sub.soft_question().as_deref(),
        Some("Destroy better1.pre-rollback-20261222T204226Z and everything on it?")
    );
    assert_eq!(
        sub.lines(),
        ["bp btrfs subvolume delete better1 better1.pre-rollback-20261222T204226Z"]
    );
    let pool = super::runner::Confirm {
        previews: vec![pv(
            &["zfs", "pool", "destroy", "tank"],
            "tank",
            &["  erases: everything on tank"],
        )],
        ..Default::default()
    };
    assert_eq!(pool.word(), Some("tank"));
    assert_eq!(pool.soft_question(), None);
}

#[test]
fn running_jobs_show_live_and_say_when_they_end() {
    let mut a = mixed_app();
    let id = a.home.scheds[0].id.clone();
    // What `bp --json schedule ls` prints while the job runs.
    let v: serde_json::Value = serde_json::from_str(&format!(
        r#"{{"schedules":[{{"id":"{id}","next":null,"last":100,"result":null,"running":100,"progress":"47%"}}]}}"#
    ))
    .unwrap();
    let states = super::job_states_of(&v);
    super::apply_job_states(&mut a, &states);
    assert!(a.message.is_none());
    assert!(
        a.home
            .arrays
            .iter()
            .flat_map(|x| &x.scheds)
            .any(|s| s.id == id && s.running.is_some())
    );
    a.screen = Screen::Jobs {
        filter: None,
        sel: 0,
    };
    let s = tall(&a);
    assert!(s.contains("running 47%"), "{s}");
    // Show Output: starts at once, no question, and its window stays open.
    press(&mut a, KeyCode::Enter);
    assert_eq!(labels(&a)[1], "Show Output");
    press(&mut a, KeyCode::Down);
    let out = press(&mut a, KeyCode::Enter);
    match out {
        Some(Outcome::Start(what, cmds)) => {
            assert!(what.starts_with("Output of job"), "{what}");
            assert_eq!(cmds[0][..2], ["schedule".to_string(), "log".into()]);
        }
        _ => panic!("Show Output should start at once"),
    }
    assert!(a.show_job);
    // It ends: the bottom line says so, wherever you are.
    a.screen = Screen::Main;
    let v: serde_json::Value = serde_json::from_str(&format!(
        r#"{{"schedules":[{{"id":"{id}","next":null,"last":100,"result":"success","running":null}}]}}"#
    ))
    .unwrap();
    super::apply_job_states(&mut a, &super::job_states_of(&v));
    assert_eq!(
        a.message.as_deref(),
        Some(format!("{id} finished: ok").as_str())
    );
    assert!(a.home.scheds.iter().all(|s| s.running.is_none()));
}
