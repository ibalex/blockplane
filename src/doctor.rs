//! `bp doctor`: which backend tools are installed, and how to install the missing ones.
//! bp never installs packages itself.

use serde::Serialize;

use crate::host::Host;

/// Package manager family, from /etc/os-release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Debian,
    Ubuntu,
    Fedora,
    Suse,
    Arch,
    Alpine,
    Unknown,
}

pub fn family(host: &dyn Host) -> Family {
    let osr = host.read("/etc/os-release").unwrap_or_default();
    let get = |k: &str| {
        osr.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")))
            .map(|v| v.trim_matches('"').to_lowercase())
            .unwrap_or_default()
    };
    let ids = format!("{} {}", get("ID"), get("ID_LIKE"));
    let has = |w: &str| ids.split_whitespace().any(|x| x == w);
    if has("ubuntu") {
        Family::Ubuntu
    } else if has("debian") {
        Family::Debian
    } else if has("fedora") || has("rhel") || has("centos") {
        Family::Fedora
    } else if has("suse") || has("opensuse") || ids.contains("opensuse") {
        Family::Suse
    } else if has("arch") {
        Family::Arch
    } else if has("alpine") {
        Family::Alpine
    } else {
        Family::Unknown
    }
}

struct Tool {
    area: &'static str,
    program: &'static str,
    /// What it is needed for.
    used_for: &'static str,
    /// Package name per family: debian/ubuntu, fedora, suse, arch, alpine.
    pkg: [&'static str; 5],
}

const TOOLS: &[Tool] = &[
    Tool {
        area: "core",
        program: "lsblk",
        used_for: "listing disks",
        pkg: ["util-linux"; 5],
    },
    Tool {
        area: "zfs",
        program: "zpool",
        used_for: "ZFS pools",
        pkg: ["zfsutils-linux", "zfs", "zfs", "zfs-utils", "zfs"],
    },
    Tool {
        area: "mdadm",
        program: "mdadm",
        used_for: "creating and repairing md arrays",
        pkg: ["mdadm"; 5],
    },
    Tool {
        area: "lvm",
        program: "vgs",
        used_for: "LVM sizes and missing-disk checks",
        pkg: ["lvm2"; 5],
    },
    Tool {
        area: "btrfs",
        program: "btrfs",
        used_for: "Btrfs filesystems",
        pkg: ["btrfs-progs"; 5],
    },
    Tool {
        area: "mergerfs",
        program: "mergerfs",
        used_for: "mergerfs pools",
        pkg: ["mergerfs"; 5],
    },
    Tool {
        area: "mergerfs",
        program: "getfattr",
        used_for: "reading mergerfs branches not in fstab",
        pkg: ["attr"; 5],
    },
    Tool {
        area: "snapraid",
        program: "snapraid",
        used_for: "SnapRAID sync, scrub and status",
        pkg: ["snapraid"; 5],
    },
    Tool {
        area: "luks",
        program: "cryptsetup",
        used_for: "LUKS encryption",
        pkg: ["cryptsetup"; 5],
    },
    Tool {
        area: "fs",
        program: "mkfs.xfs",
        used_for: "XFS filesystems (the default)",
        pkg: ["xfsprogs"; 5],
    },
    Tool {
        area: "fs",
        program: "mkfs.ext4",
        used_for: "ext4 filesystems",
        pkg: ["e2fsprogs"; 5],
    },
    Tool {
        area: "disks",
        program: "smartctl",
        used_for: "SMART health and disk tests",
        pkg: ["smartmontools"; 5],
    },
    Tool {
        area: "disks",
        program: "badblocks",
        used_for: "bp disk burn-in (write test of new disks)",
        pkg: ["e2fsprogs"; 5],
    },
    Tool {
        area: "disks",
        program: "fio",
        used_for: "bp bench",
        pkg: ["fio"; 5],
    },
];

#[derive(Debug, Serialize)]
pub struct Check {
    pub area: &'static str,
    pub program: &'static str,
    pub used_for: &'static str,
    pub found: bool,
    pub package: &'static str,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub family: Family,
    pub tools: Vec<Check>,
    /// One command that installs everything missing, when bp knows the package manager.
    pub install: Option<String>,
    pub notes: Vec<String>,
}

fn pkg_index(fam: Family) -> usize {
    match fam {
        Family::Debian | Family::Ubuntu | Family::Unknown => 0,
        Family::Fedora => 1,
        Family::Suse => 2,
        Family::Arch => 3,
        Family::Alpine => 4,
    }
}

/// The package that has `program` on this family (other programs of a package that
/// doctor lists under one name count too: vgcreate is lvm2, mkfs.btrfs btrfs-progs).
pub fn package(fam: Family, program: &str) -> Option<&'static str> {
    let p = match program {
        "vgcreate" | "lvcreate" | "pvcreate" => "vgs",
        "mkfs.btrfs" => "btrfs",
        "zfs" => "zpool",
        other => other,
    };
    TOOLS
        .iter()
        .find(|t| t.program == p)
        .map(|t| t.pkg[pkg_index(fam)])
}

/// "needs zfsutils-linux: sudo apt install zfsutils-linux" for missing programs.
pub fn needs(fam: Family, programs: &[&str]) -> String {
    let mut pkgs: Vec<&str> = programs
        .iter()
        .map(|p| package(fam, p).unwrap_or(p))
        .collect();
    pkgs.dedup();
    let list = pkgs.join(" and ");
    match install_command(fam, &pkgs) {
        Some(cmd) => format!("needs {list}: {cmd}"),
        None => format!("needs {list}"),
    }
}

pub fn report(host: &dyn Host) -> Report {
    let fam = family(host);
    let idx = pkg_index(fam);
    let tools: Vec<Check> = TOOLS
        .iter()
        .map(|t| Check {
            area: t.area,
            program: t.program,
            used_for: t.used_for,
            found: host.has(t.program),
            package: t.pkg[idx],
        })
        .collect();
    let mut missing: Vec<&str> = tools
        .iter()
        .filter(|c| !c.found)
        .map(|c| c.package)
        .collect();
    missing.dedup();
    let install = (!missing.is_empty())
        .then(|| install_command(fam, &missing))
        .flatten();
    let mut notes = vec![];
    let zfs_note = match fam {
        Family::Debian => Some(
            "ZFS on Debian is in the contrib component: add `contrib` to the Components line in /etc/apt/sources.list.d/debian.sources, then install linux-headers-amd64 and zfs-dkms along with zfsutils-linux",
        ),
        Family::Fedora => Some(
            "ZFS on Fedora/RHEL comes from the OpenZFS repository (zfsonlinux.org), not the distribution",
        ),
        Family::Arch => Some("ZFS on Arch comes from the archzfs repository or the AUR"),
        Family::Suse => Some("ZFS on openSUSE comes from the filesystems repository on OBS"),
        Family::Ubuntu | Family::Alpine | Family::Unknown => None,
    };
    if let Some(n) = zfs_note.filter(|_| tools.iter().any(|c| c.area == "zfs" && !c.found)) {
        notes.push(n.to_string());
    }
    if fam == Family::Fedora && tools.iter().any(|c| c.area == "snapraid" && !c.found) {
        notes.push(
            "SnapRAID is not in Fedora's repositories; build it from snapraid.it or use COPR"
                .into(),
        );
    }
    Report {
        family: fam,
        tools,
        install,
        notes,
    }
}

fn install_command(fam: Family, pkgs: &[&str]) -> Option<String> {
    let p = pkgs.join(" ");
    Some(match fam {
        Family::Debian | Family::Ubuntu => format!("sudo apt install {p}"),
        Family::Fedora => format!("sudo dnf install {p}"),
        Family::Suse => format!("sudo zypper install {p}"),
        Family::Arch => format!("sudo pacman -S {p}"),
        Family::Alpine => format!("doas apk add {p}"),
        Family::Unknown => return None,
    })
}

pub fn render(r: &Report) -> String {
    let mut rows = vec![
        ["AREA", "TOOL", "STATUS", "PACKAGE", "NEEDED FOR"]
            .map(String::from)
            .to_vec(),
    ];
    for c in &r.tools {
        rows.push(vec![
            c.area.into(),
            c.program.into(),
            if c.found {
                "found".into()
            } else {
                "missing".into()
            },
            c.package.into(),
            c.used_for.into(),
        ]);
    }
    let mut out = crate::render::table(&rows);
    match (&r.install, r.tools.iter().any(|c| !c.found)) {
        (Some(cmd), _) => out.push_str(&format!("\nTo install what is missing:\n  {cmd}\n")),
        (None, true) => out.push_str("\nInstall the missing packages with your package manager.\n"),
        (None, false) => out.push_str("\nEverything bp can use is installed.\n"),
    }
    for n in &r.notes {
        out.push_str(&format!("note: {n}\n"));
    }
    out
}

/// The install hint for one program, for error messages elsewhere.
pub fn hint(host: &dyn Host, program: &str) -> String {
    let r = report(host);
    match r.tools.iter().find(|c| c.program == program) {
        Some(c) => match install_command(r.family, &[c.package]) {
            Some(cmd) => format!("{program} is not installed; install it with: {cmd}"),
            None => format!("{program} is not installed (package {})", c.package),
        },
        None => format!("{program} is not installed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_commands() {
        assert_eq!(
            install_command(Family::Debian, &["mdadm", "lvm2"]).unwrap(),
            "sudo apt install mdadm lvm2"
        );
        assert_eq!(install_command(Family::Unknown, &["x"]), None);
        assert_eq!(
            needs(Family::Debian, &["mdadm", "vgcreate"]),
            "needs mdadm and lvm2: sudo apt install mdadm lvm2"
        );
        assert_eq!(
            needs(Family::Fedora, &["zpool"]),
            "needs zfs: sudo dnf install zfs"
        );
        assert_eq!(needs(Family::Unknown, &["mkfs.btrfs"]), "needs btrfs-progs");
    }
}
