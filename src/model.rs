//! What bp knows about the machine's storage. Serialized as-is for `--json`.

use serde::Serialize;

/// Version of the JSON output. Bumped only on breaking changes.
pub const JSON_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Health {
    Ok,
    #[default]
    Unknown,
    Degraded,
    Faulted,
}

impl Health {
    pub fn as_str(self) -> &'static str {
        match self {
            Health::Ok => "ok",
            Health::Unknown => "unknown",
            Health::Degraded => "degraded",
            Health::Faulted => "faulted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Zfs,
    Mdadm,
    Lvm,
    Btrfs,
    Mergerfs,
    Snapraid,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Zfs => "zfs",
            Backend::Mdadm => "mdadm",
            Backend::Lvm => "lvm",
            Backend::Btrfs => "btrfs",
            Backend::Mergerfs => "mergerfs",
            Backend::Snapraid => "snapraid",
        }
    }
}

/// A whole physical device.
#[derive(Debug, Clone, Serialize)]
pub struct Disk {
    /// Kernel name, e.g. `sda`, `nvme0n1`.
    pub name: String,
    /// Stable path under /dev/disk/by-id, when there is one.
    pub by_id: Option<String>,
    pub size: u64,
    /// `hdd`, `ssd` or `nvme`.
    pub kind: String,
    pub transport: Option<String>,
    /// Maker, when the disk reports a useful one (not `ATA`).
    pub vendor: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    /// World Wide Name, the id printed on many disk labels (`0x5000c500...`).
    pub wwn: Option<String>,
    pub firmware: Option<String>,
    /// What uses this disk or its partitions. Empty means free.
    pub used_by: Vec<Usage>,
    pub partitions: Vec<Partition>,
}

impl Disk {
    /// Nothing active uses it. It may still carry an old signature (see `used_by`
    /// entries with `inactive`), which bp wipes before using the disk.
    pub fn is_free(&self) -> bool {
        self.used_by.iter().all(|u| u.inactive)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Partition {
    pub name: String,
    pub size: u64,
    pub fstype: Option<String>,
    pub label: Option<String>,
    pub uuid: Option<String>,
    pub mountpoint: Option<String>,
}

/// One use of a disk (or one of its partitions).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Usage {
    /// The partition or disk that is used (`sda1`, `sda`).
    pub device: String,
    /// `array`, `filesystem`, `swap`, `luks`, `signature` ...
    pub kind: String,
    /// Short human description: `zfs tank (raidz1-0)`, `xfs /mnt/disk1`.
    pub what: String,
    /// True for things bp found on disk that nothing is using (a stale label).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub inactive: bool,
    /// For an array member: the backend's state word (`online`, `active`, `faulty`,
    /// `spare`, `data` ...), the same as the member's `state` in `bp ls --json`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// For an array member: the array's name (`tank`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub array: Option<String>,
    /// For an array member: its place in the array (`raidz1-0`, `data`, `parity`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// A node in an array's "disks" branch: a group (vdev, data/parity set) or a member.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum DiskNode {
    Group {
        name: String,
        state: Option<String>,
        children: Vec<DiskNode>,
    },
    Member(Member),
}

#[derive(Debug, Clone, Serialize)]
pub struct Member {
    /// What the backend calls it: a device path, `d1`, `/mnt/disk1`.
    pub name: String,
    /// The underlying disk, when known (`sda`).
    pub disk: Option<String>,
    /// The device used, if not the whole disk (`sda1`).
    pub device: Option<String>,
    pub size: Option<u64>,
    /// The disk's identity, copied from the disk list for convenience.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by_id: Option<String>,
    /// Backend's state word: `online`, `active`, `faulty`, `spare`, `data`, `parity` ...
    pub state: String,
    pub health: Health,
}

/// Something an array holds: dataset, zvol, subvolume, LV, filesystem, mergerfs mount.
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    pub name: String,
    /// `dataset`, `zvol`, `subvolume`, `lv`, `filesystem`, `mergerfs`.
    pub kind: String,
    pub mountpoint: Option<String>,
    pub used: Option<u64>,
    pub size: Option<u64>,
    /// What is on it: `xfs`, `ext4`, `luks, xfs`, `zfs`, `btrfs`, `zvol: ext4`; None if empty.
    pub fs: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// bp's generic word for a top-level storage unit.
#[derive(Debug, Clone, Serialize)]
pub struct Array {
    pub name: String,
    /// The backends involved, bottom first (`["mergerfs", "snapraid"]` is one array).
    pub backends: Vec<Backend>,
    /// Layers stacked on top, bottom first, e.g. `["luks", "btrfs"]`.
    pub layers: Vec<String>,
    /// e.g. `raidz1, 3 disks`.
    pub layout: String,
    /// The backend's id: ZFS pool GUID, md array UUID, Btrfs filesystem UUID.
    pub uuid: Option<String>,
    pub size: Option<u64>,
    pub used: Option<u64>,
    pub health: Health,
    /// Short reasons when health isn't ok.
    pub problems: Vec<String>,
    /// Backend's own record of the last scrub, when it keeps one.
    pub last_scrub: Option<String>,
    /// When the last scrub finished (unix seconds), when known.
    pub last_scrub_time: Option<i64>,
    /// Errors the last scrub found.
    pub scrub_errors: Option<u64>,
    /// SnapRAID: when the last sync finished (content file time), unix seconds.
    pub last_sync_time: Option<i64>,
    /// ZFS free-space fragmentation, percent.
    pub fragmentation: Option<u64>,
    /// Main mount point, if the array has one.
    pub mountpoint: Option<String>,
    /// The array's own block device, when it has one (`md127`).
    pub device: Option<String>,
    pub disks: Vec<DiskNode>,
    pub volumes: Vec<Volume>,
}

impl Array {
    pub fn backend_label(&self) -> String {
        let mut parts: Vec<&str> = self.backends.iter().map(|b| b.as_str()).collect();
        parts.extend(self.layers.iter().map(|s| s.as_str()));
        parts.join(" + ")
    }
}

/// Everything bp found.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Inventory {
    pub arrays: Vec<Array>,
    pub disks: Vec<Disk>,
    /// Filesystems (or LUKS volumes) straight on a disk or partition that no array
    /// uses, mounted or not: `bp volume ls` lists them with no array.
    pub volumes: Vec<Volume>,
    /// Things bp could not look at (tool missing, permission denied).
    pub notes: Vec<String>,
}
