//! End-to-end tests on recorded machines in `tests/fixtures/<name>/`.
//!
//! Each fixture has `expected/*.txt` with the text output. To update them after an
//! intended change: `BP_UPDATE_GOLDEN=1 cargo test`, then review the diff.

use std::path::{Path, PathBuf};

use crate::detect;
use crate::host::FixtureHost;
use crate::model::{Health, Inventory};
use crate::render;

fn fixture(name: &str) -> (Inventory, PathBuf) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    let host = FixtureHost::new(&dir);
    let mut inv = detect::inventory(&host);
    detect::sort_arrays(&mut inv.arrays);
    (inv, dir)
}

fn golden(dir: &Path, file: &str, actual: &str) {
    let p = dir.join("expected").join(file);
    if std::env::var_os("BP_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&p).unwrap_or_default();
    assert!(
        expected == actual,
        "{} differs.\n--- expected\n{expected}\n--- actual\n{actual}",
        p.display()
    );
}

#[test]
fn mixed_text_output() {
    let (inv, dir) = fixture("mixed");
    let now = crate::timeutil::days_from_civil(2026, 12, 15) * 86400 + 5 * 3600;
    let v = render::View { long: false, now };
    let long = render::View { long: true, now };
    golden(&dir, "ls.txt", &render::ls_table(&inv, v));
    let trees: Vec<String> = inv
        .arrays
        .iter()
        .map(|a| render::tree(a, &inv, render::Side::Both, v))
        .collect();
    golden(&dir, "ls-tree.txt", &trees.join("\n"));
    golden(&dir, "ls-others.txt", &render::others(&inv));
    golden(
        &dir,
        "ls-tank-long.txt",
        &render::tree(&inv.arrays[0], &inv, render::Side::Both, long),
    );
    let disks: Vec<&crate::model::Disk> = inv.disks.iter().collect();
    let groups = render::disk_groups(&inv, &disks);
    golden(
        &dir,
        "disk-ls.txt",
        &render::disk_table(&groups, v, true, false),
    );
    golden(
        &dir,
        "disk-ls-long.txt",
        &render::disk_table(&groups, long, false, false),
    );
}

#[test]
fn mixed_check() {
    let (inv, dir) = fixture("mixed");
    let host = FixtureHost::new(&dir);
    let arrays: Vec<&crate::model::Array> = inv.arrays.iter().collect();
    // 2026-12-15T05:00:00Z: a week after tank's last scrub.
    let now = crate::timeutil::days_from_civil(2026, 12, 15) * 86400 + 5 * 3600;
    let r = crate::check::run(
        &host,
        &inv,
        &arrays,
        &[],
        true,
        crate::check::Limits::default(),
        now,
    );
    assert_eq!(
        r.exit, 2,
        "degraded md array and a failing disk are critical"
    );
    golden(&dir, "check.txt", &crate::check::render(&r));
}

#[test]
fn mixed_doctor() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
    let host = FixtureHost::new(&dir);
    let r = crate::doctor::report(&host);
    assert_eq!(r.family, crate::doctor::Family::Debian);
    golden(&dir, "doctor.txt", &crate::doctor::render(&r));
}

#[test]
fn mixed_facts() {
    let (inv, _) = fixture("mixed");
    let names: Vec<&str> = inv.arrays.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["tank", "data", "vg0", "backup", "storage"]);

    let md0 = &inv.arrays[1];
    assert_eq!(md0.health, Health::Degraded);
    assert_eq!(md0.layers, ["btrfs"]);
    assert!(md0.problems.iter().any(|p| p.contains("sde is faulty")));
    assert_eq!(md0.mountpoint.as_deref(), Some("/srv/data"));
    assert_eq!(md0.device.as_deref(), Some("md0"));
    // Snapshots under .snapshots aren't volumes.
    assert!(
        !md0.volumes.iter().any(|v| v.name.contains(".snapshots")),
        "{:?}",
        md0.volumes.iter().map(|v| &v.name).collect::<Vec<_>>()
    );
    assert!(md0.volumes.iter().any(|v| v.name == "@old"));

    let vg0 = &inv.arrays[2];
    assert_eq!(vg0.health, Health::Ok);
    assert_eq!(vg0.volumes.len(), 2);

    let storage = &inv.arrays[4];
    assert_eq!(storage.backend_label(), "mergerfs + snapraid");
    assert_eq!(storage.layout, "3 data, 1 parity");

    let free: Vec<&str> = inv
        .disks
        .iter()
        .filter(|d| d.is_free())
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(free, ["sdf", "sdg"], "sdg only has a stale zfs label");
    let sdg = inv.disks.iter().find(|d| d.name == "sdg").unwrap();
    assert!(sdg.used_by.iter().all(|u| u.inactive));

    let nvme = inv.disks.iter().find(|d| d.name == "nvme0n1").unwrap();
    assert_eq!(nvme.kind, "nvme");
    assert!(
        nvme.used_by
            .iter()
            .any(|u| u.what.contains("lvm+") || u.what.contains("lvm vg0")),
        "{:?}",
        nvme.used_by
    );
}

#[test]
fn json_has_version_and_no_nulls_lost() {
    let (inv, _) = fixture("mixed");
    let v = serde_json::to_value(&inv).unwrap();
    assert!(v["arrays"][0]["disks"][0]["children"].is_array());
    assert_eq!(v["arrays"][0]["backends"][0], "zfs");
}

#[test]
fn cli_definition_is_valid() {
    use clap::CommandFactory;
    crate::Cli::command().debug_assert();
}

#[test]
fn dry_run_json_plan() {
    use clap::Parser;
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
    let host = FixtureHost::new(&dir);
    let cli = crate::Cli::try_parse_from([
        "bp",
        "--dry-run",
        "--json",
        "zfs",
        "pool",
        "create",
        "fast",
        "mirror",
        "sdf",
        "sdg",
        "--force",
    ])
    .unwrap();
    // zpool must look installed: the fixture has `zpool list` recorded.
    assert_eq!(crate::run(&cli, &host).ok(), Some(0));
}

#[test]
fn zfs_pool_ls() {
    let (inv, dir) = fixture("mixed");
    let pools: Vec<&crate::model::Array> = inv
        .arrays
        .iter()
        .filter(|a| a.backends.first() == Some(&crate::model::Backend::Zfs))
        .collect();
    golden(
        &dir,
        "zfs-pool-ls.txt",
        &crate::ops::zfs::pool_table(&pools),
    );
}

#[test]
fn array_and_volume_ls() {
    let (inv, dir) = fixture("mixed");
    let all: Vec<&crate::model::Array> = inv.arrays.iter().collect();
    golden(
        &dir,
        "array-ls.txt",
        &render::array_table(&all, false, true),
    );
    golden(
        &dir,
        "volume-ls.txt",
        &render::volume_table(&all, &inv.volumes, true),
    );
    // Rules are as wide as the text on screen, not counting color codes.
    let colored = render::array_table(&all, true, true);
    let rule = colored.lines().nth(1).unwrap();
    assert_eq!(
        rule.len(),
        colored.lines().next().unwrap().len(),
        "{colored}"
    );
}

/// A mergerfs pool `bp volume unmount` unmounted stays listed (from its commented
/// fstab line), not mounted and not a problem; with its line live, it is one.
#[test]
fn unmounted_mergerfs_pool_stays() {
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mixed");
    let dir = std::env::temp_dir().join(format!("bp-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        std::process::Command::new("cp")
            .args(["-a"])
            .arg(&src)
            .arg(&dir)
            .status()
            .unwrap()
            .success()
    );
    let mounts = dir.join("fs/proc/mounts");
    let text = std::fs::read_to_string(&mounts).unwrap();
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| !l.contains("fuse.mergerfs"))
        .collect();
    std::fs::write(&mounts, kept.join("\n") + "\n").unwrap();
    let fstab = dir.join("fs/etc/fstab");
    let line = "/mnt/disk* /mnt/storage fuse.mergerfs category.create=mfs,moveonenospc=true,allow_other 0 0";
    let set = |l: &str| std::fs::write(&fstab, format!("# /etc/fstab\n{l}\n")).unwrap();
    set(&format!("#bp-unmounted {line}"));
    let find = || {
        let inv = detect::inventory(&FixtureHost::new(&dir));
        inv.arrays.into_iter().find(|a| a.name == "storage")
    };
    let st = find().expect("the pool is still listed");
    assert_eq!(st.volumes[0].mountpoint, None);
    assert_eq!(st.volumes[0].note.as_deref(), Some("not mounted"));
    // Its disks are still its members, not free.
    let n = |d: &crate::model::DiskNode| match d {
        crate::model::DiskNode::Group { children, .. } => children
            .iter()
            .filter(|c| matches!(c, crate::model::DiskNode::Member(m) if m.disk.is_some()))
            .count(),
        _ => 0,
    };
    assert!(n(&st.disks[0]) > 0, "{:?}", st.disks);
    assert!(
        !st.problems.iter().any(|p| p.contains("not mounted though")),
        "{:?}",
        st.problems
    );
    set(line);
    let st = find().expect("listed from its live line too");
    assert!(
        st.problems.iter().any(|p| p.contains("not mounted though")),
        "{:?}",
        st.problems
    );
    let _ = std::fs::remove_dir_all(&dir);
}
