# blockplane: design notes

What `bp` does and why, written while it was being built. Most of it works today;
parts marked "later" or "planned", ZFS native encryption, `bp disk partition` and
`bp fs` don't exist yet. `bp --help` is the reference for what your version has.

blockplane is one thing: a Rust command line tool for setting up, checking and
looking after storage on a Linux box. The command is `bp`.

## 1. Goals

- One CLI for six storage backends: **ZFS**, **mdadm**, **LVM**, **Btrfs**,
  **mergerfs** and **SnapRAID**, including the usual stacks (mdadm + Btrfs/ext4/XFS,
  mdadm + LVM, mergerfs + SnapRAID), plus the layers under and over them:
  **partitioning**, **LUKS encryption** (and ZFS native encryption) and
  **filesystems** (section 8a).
- One view of everything (`bp ls`), one health check (`bp check`), one disk test
  (`bp disk check`), whatever the backend.
- Backend commands keep each backend's own words (pool, vdev, array, subvolume, branch,
  parity). No fake abstraction over them.
- Safe by default: show the exact commands before a change, refuse disks that are in
  use, ask before anything destructive.
- Scriptable: `--json` everywhere, `--dry-run` on every change, fixed exit codes. That
  is what makes it work from Ansible, cron or a monitoring system.
- Schedules (scrub, SMART tests, SnapRAID sync/scrub, health checks) kept in one JSON
  config and run by systemd timers that bp writes. No daemon.
- A single static binary with no runtime dependencies besides the backend tools
  themselves.

### Not in scope (for now)

- Shares (SMB/NFS). Maybe later, deliberately left off this spec.
- Backups. restic, resticprofile and autorestic already do this well.
- Dashboards and server management. (A storage web UI on top of the commands is
  planned: section 12c.)
- Managing other hosts. Run bp on each host, or drive it from Ansible (section 10).
- bcache, Stratis. Not asked for; the data model leaves room.

## 2. Why another tool

| Tool | What it covers | Gap |
|---|---|---|
| system-storage-manager (`ssm`) | LVM, Btrfs, md, LUKS in one CLI | No ZFS, mergerfs or SnapRAID; little development |
| Stratis, udisks/blivet | Red Hat storage stack, libraries + daemons | No ZFS, mergerfs, SnapRAID; daemon-based |
| snapraid-runner, snapraid-btrfs | Scheduled SnapRAID sync/scrub with safety thresholds | SnapRAID only |
| sanoid/syncoid | ZFS snapshots and replication | ZFS only, snapshots only |
| smartd | Scheduled SMART tests and alerts | Disks only, no view of arrays |
| openmediavault, Cockpit, TrueNAS | Many backends | Web UIs or whole distros, not a CLI |

The gap: nothing gives one CLI across all of these backends. bp adds that: one
listing, one health check with monitoring-friendly exit codes, JSON output, safe disk selection, and
generated timers. Replacing a failed disk is a different dance on every backend, and
that is exactly when people get it wrong.

## 3. Words

- **disk**: a whole physical device. Always shown with its short name (`sda`) and
  recorded by its stable `/dev/disk/by-id/...` path.
- **array**: bp's generic word for one top-level storage unit, whatever the backend:
  a ZFS pool, an md array, a multi-device Btrfs filesystem, or a mergerfs pool (with
  its SnapRAID set). Used only by the generic commands (`ls`, `check`, `scrub`,
  `replace`).
- **volume**: what an array holds and you use: ZFS datasets and zvols, Btrfs
  subvolumes, the filesystem on an md array, the mergerfs mount.
- **backend**: zfs, mdadm, btrfs, mergerfs, snapraid.

Array names are the native names: the pool name, the md name (`md0` or
`/dev/md/data`), the Btrfs label, the mergerfs mount's last path part. If two collide,
use `backend:name` (`zfs:tank`).

## 4. Command layout

```text
bp ls [ARRAY] [--tree [--disks | --volumes]] [--json]   volumes, arrays, disks at a glance
bp check [ARRAY|DISK...] [--json]                  read-only health check (all arrays and all disks, unused ones marked)
bp scrub ARRAY [--follow] [--json]                 start the backend's scrub
bp repair ARRAY [--dry-run]                        diagnose a degraded array and fix it
bp replace ARRAY OLD NEW [--dry-run]               swap a disk, the right way for the backend
bp rebuild ARRAY [--follow]                        follow a resilver/rebuild
bp snapshot create|ls|rollback|clone|destroy|prune zfs|btrfs ...  snapshots, with retention
bp bench TARGET [--quick] [--json]                IOPS/throughput benchmark (fio)

bp disk ls [--free] [--json]                       disks: state, ARRAY, role
bp array ls [ARRAY] [--json]                       arrays: layout, state, size, used, free, disks
bp volume ls [ARRAY] [--json]                      volumes with their ARRAY, used, own size/free
bp disk info DISK [--json]                         identity, SMART summary, partitions
bp disk check DISK... [--short|--long] ...          SMART self-test with progress
bp disk burn-in DISK... --yes                      destructive test for new disks
bp disk partition DISK ...                         GPT partitioning
bp disk format DISK [--fs xfs|ext4|btrfs] [--mount PATH] [-L L]  GPT + one partition + fs (+ fstab, mount); XFS default
bp fs format|mount|unmount|resize|ls ...           filesystems on any block device
bp luks format|open|close|ls|key ...               LUKS2 encryption
bp disk wipe DISK [--unmount] [--zero]             free a used data disk (partitions, signatures)
bp disk offline|online ARRAY DISK                  take a member out / back in

bp zfs ...                                         ZFS, in ZFS words
bp mdadm ...                                       md arrays
bp lvm ...                                         LVM volume groups and logical volumes
bp btrfs ...                                       Btrfs
bp mergerfs ...                                    mergerfs pools
bp snapraid ...                                    SnapRAID

bp schedule ls | apply | run ID | history          timers from the config file
bp compare FILE [FILE2]                           what changed since a saved `ls`/`bench` JSON
bp config check | show | path                      validate and show the config
bp doctor                                         which backend tools are installed, how to add the rest
```

Global flags: `--json`, `--dry-run` (on any change), `--yes` (skip confirmation),
`--no-input` (never prompt or start a wizard),
`-q/--quiet`, `-v/--verbose` (print every command run), `--no-color`.

`ARRAY` is optional on `ls` and `check`: no argument means everything.

### Menu shape

- `bp --help` groups the commands by what you are doing. The commands themselves stay
  where they are; only the help is grouped:
  - **Inspect**: `ls`, `array`, `volume`, `disk`, `check`, `doctor` (later `bench`, `compare`).
  - **Maintain**: `scrub`, `repair`, `replace`, `rebuild`, `snapshot`, `schedule`.
  - **Configure**: `zfs`, `mdadm`, `lvm`, `btrfs`, `luks`, `mergerfs`, `snapraid` (later `fs`).
- At most three words after `bp`: `bp BACKEND NOUN VERB` (`bp zfs dataset clone`,
  `bp luks key add`). Anything that would go deeper becomes a flag or an argument.
  A unit test walks the command tree and fails on a fourth level.
- A backend on its own (`bp zfs`, `bp luks`) prints its list (the same as its `ls`:
  `bp zfs` shows POOLS and DATASETS), then a `Commands:` block with one line per noun
  and its verbs, then `Run "bp zfs <cmd> --help" for details.` With `--json` it prints
  only the list. Every backend has an `ls` for this (`bp btrfs ls`: FILESYSTEMS and
  SUBVOLUMES; `bp snapraid ls`: ARRAYS and VOLUMES).

  ```text
  $ bp zfs
  POOLS
      ...


  DATASETS
      ...


  Commands:
      bp zfs          ls
      bp zfs pool     create, destroy, import, export, add, attach, replace, expand, ls, status
      bp zfs dataset  create, destroy, set, get, ls, clone, promote
      bp zfs volume   create, ls, resize, destroy, clone

  Run "bp zfs <cmd> --help" for details.
  ```
- `bp map` (the boxed picture) was dropped: `bp ls` and `bp ls --tree` cover it.

### Flat lists

Three one-line-per-thing lists that join on the array name, for reading at a glance
and for scripts (`--json`); `bp ls` prints all three. In every table the array comes
first: ARRAY is the first column (NAME in the array list itself).

- `bp disk ls`: ARRAY, NAME, ..., STATE, ROLE, NOTE. ARRAY (the array the disk is directly in; for LVM on md that is
  the md array; comma-joined when its partitions are in several), ROLE (`raidz1-0`,
  `data`, `parity`, `spare`), NOTE (other uses such as `vfat /boot/efi`, and stale
  labels in brackets). A disk used outside any array has STATE `used`.
- `bp array ls`: NAME, BACKEND (with layers: `mdadm + btrfs`), LAYOUT, STATE, SIZE,
  USED, FREE, USE%, DISKS (count).
- `bp volume ls`: ARRAY, NAME, TYPE, MOUNT, USED, SIZE, FREE. SIZE only where the
  volume has its own limit (an LV, a zvol); FREE is then its own (a mounted LV's
  free space). Volumes without a limit (datasets, subvolumes, mergerfs) show `-` for
  SIZE and their array's free space as FREE, which every volume on it uses up.

## 5. `bp ls`

Default: the three flat lists of section 4, in the order of the
storage-models picture, top down: `bp volume ls`, then `bp array ls`, then
`bp disk ls`, each under a heading (VOLUMES, ARRAYS, DISKS) with two blank lines
between them. Every table has a rule under its header
and between arrays (the array list between every row, for the same look).
`bp ls NAME` shows just that array's volumes, its line and its disks. `--tree`
gives the tree below for every array, followed by free disks and disks of arrays that
aren't active (exported pools, stopped md arrays). `bp ls --table` gives the older
one row per array:

```console
$ bp ls --table
NAME     BACKEND              LAYOUT              SIZE    USED  HEALTH    LAST SCRUB
tank     zfs                  raidz1, 3 disks     10.9T   41%   ok        4 days ago
md0      mdadm + btrfs        raid5, 4 disks       5.4T   62%   degraded  12 days ago
storage  mergerfs + snapraid  3 data, 1 parity    24.0T   70%   ok        sync 1d, scrub 6d
backup   btrfs                raid1, 2 disks       3.6T   18%   ok        never
free disks: sdf (4.0T), sdg (4.0T)
```

### The tree

An array has disks under it and volumes on top of it, so a single tree mixes the two
directions. To keep it readable, every array in the tree has the same two fixed
branches, always in this order: **disks** (what it is built on) and **volumes**
(what it holds). Stacked layers (md under Btrfs) are named on the array's own line, not
as extra tree levels.

```console
$ bp ls tank --tree
tank  zfs raidz1  10.9T  41% used  ok
├─ disks
│  └─ raidz1-0
│     ├─ sda  WDC_WD40EFRX_WD-WCC4E1234567  3.6T  ok
│     ├─ sdb  WDC_WD40EFRX_WD-WCC4E2345678  3.6T  ok
│     └─ sdc  WDC_WD40EFRX_WD-WCC4E3456789  3.6T  ok
└─ volumes
   ├─ tank           /tank          120G
   ├─ tank/media     /tank/media    3.9T
   └─ tank/vm-disk   zvol           100G
```

```console
$ bp ls md0 --tree
md0  mdadm raid5 → btrfs  /srv/data  5.4T  62% used  degraded (1 disk faulty)
├─ disks
│  ├─ sdd  ST4000VN008_ZDH1AAAA  3.6T  active
│  ├─ sde  ST4000VN008_ZDH1BBBB  3.6T  faulty
│  ├─ sdh  ST4000VN008_ZDH1CCCC  3.6T  active
│  └─ sdi  ST4000VN008_ZDH1DDDD  3.6T  active
└─ volumes
   ├─ @data     /srv/data      3.1T
   └─ @backups  (not mounted)  240G
```

```console
$ bp ls storage --tree
storage  mergerfs + snapraid  /mnt/storage  24.0T  70% used  ok
├─ disks
│  ├─ d1      sdj  /mnt/disk1    xfs  8.0T  data
│  ├─ d2      sdk  /mnt/disk2    xfs  8.0T  data
│  ├─ d3      sdl  /mnt/disk3    xfs  8.0T  data
│  └─ parity  sdm  /mnt/parity1  xfs  8.0T  parity (not in mergerfs)
└─ volumes
   └─ /mnt/storage  mergerfs, create policy epmfs
```

- `bp ls --tree` shows every array this way; `bp ls NAME --tree` just one. `-l/--long` adds WWN
  and by-id per disk. Unmounted subvolumes are listed as `(not mounted)`.
- Every change command keeps this view true: destroying a pool clears its labels
  (`--keep-labels` to keep them), `bp mdadm remove` erases the removed disk's
  superblock (`--keep-label`), and the integration tests check `bp ls --json`
  after each change.
- `--disks` or `--volumes` shows only one side of the tree (and implies `--tree`).
- Change commands (create, add) still print the tree of the array they changed.
- `bp disk ls` is the other direction: each disk, and what uses it (array and role,
  mounted filesystem, or **free**).

## 6. `bp check`

The health check is a first-class feature, not a side command: it is the main reason
to keep bp installed after the setup is done.

Read-only. Looks at every array (or the ones named) and their disks, and reports
findings with a level: ok, warning, critical, unknown.

What it checks, per backend:

| Backend | Checks |
|---|---|
| all | member disks' SMART overall health, reallocated/pending sectors, temperature; filesystem usage (warn 80%, critical 90%, configurable); last scrub age |
| zfs | pool state, vdev errors (read/write/checksum), last scrub result, free-space fragmentation (FRAG) |
| mdadm | array state from `/proc/mdstat` and `mdadm --detail`, faulty/missing members, resync in progress, mismatch_cnt after check |
| btrfs | `btrfs device stats` error counters, missing devices, unallocated space, data/metadata allocation (needs a balance?) |
| mergerfs | mount present, every branch mounted (a missing branch silently fills the root disk) |
| snapraid | last sync age, `snapraid status` errors, files changed since sync |

**Fragmentation** is reported as information, not a failure, because it is rarely
something to act on by itself:

- ZFS `FRAG` is free-space fragmentation, not file fragmentation. It matters only
  when combined with a nearly full pool, so bp raises a warning only when both are
  high (for example FRAG over 50% and usage over 80%), and shows it as info otherwise.
- Btrfs: the useful signal is allocation, not fragmentation: little unallocated space
  while data chunks are mostly empty means a `btrfs balance` is due. bp says so.
- ext4/XFS (md arrays, mergerfs branches): file fragmentation via `e4defrag -c` /
  `xfs_db -r -c frag`, only with `bp check --deep`, because it reads a lot.

Exit codes follow the Nagios/monitoring-plugin convention so `bp check` drops straight
into Nagios, Icinga, Zabbix or a plain cron job: 0 ok, 1 warning, 2 critical,
3 unknown.

```console
$ bp check
CRITICAL  md0       disk sde is faulty; array degraded (3 of 4)
WARNING   storage   last snapraid sync 9 days ago (limit 2 days)
OK        tank, backup
$ echo $?
2
```

The backends don't all remember scrub history (md doesn't), so bp keeps a minimal
record of scrubs and disk tests in `/var/lib/blockplane/history.jsonl`, only what
`check` needs to report "last scrub" ages. Milestone 2 records disk tests (one JSON
line per finished test); scrubs are added with `bp scrub` (milestone 5).

`bp check` with no arguments checks every array and every disk; `bp check ARRAY...`
checks only those arrays. An unknown array name or another error exits 3 (unknown).
The same message on many disks is shown once ("14 disks  SMART unavailable: ...").

### Later: events and logging

As a first-class feature, health checking will eventually need to fire events (state
changes such as ok → degraded, a disk test failing, a scrub finding errors) and keep a
proper log of results. That design waits until the commands themselves have
stabilized; v1 only reports state and exit codes, which monitoring systems can already
act on. Until then, schedule hooks (section 11, `on_failure`) are the way to get told.

## 7. `bp disk check`

Runs a SMART self-test and follows it to the end.

```console
$ bp disk check sdf --long
sdf  WDC_WD40EFRX_WD-WCC4E7654321  long self-test
[#########...........................]  24%  about 6h 10m left
```

- `--short` (default) or `--long`; `--conveyance` where supported.
- Several disks at once run in parallel, one progress line each.
- `--no-wait`: start the test and return; `bp disk check sdf --status` shows progress
  later.
- `-o FILE`: write the full result (the `smartctl -x` report, plus bp's summary).
- `--json`: progress as JSON lines on stdout while running, then one final result
  object.
- Exit code: 0 passed, 2 failed, 3 could not run (USB bridge without SMART, etc.).
- Ctrl-C stops following and leaves the test running on the disk; `--abort` stops it.
  (An "abort or leave running?" prompt can come with the wizards, milestone 7.)

`bp disk burn-in` is for new disks: SMART short test, full `badblocks -wsv` write test,
SMART long test, then a comparison of SMART counters before and after. It destroys
data, so it refuses any disk that is in use and needs `--yes`.

Built 2026-12-20: `bp disk burn-in DISK... [--quick]`. Several disks run side by side,
one progress line each (stage, badblocks pattern N/4 write/read %, errors, elapsed).
Confirm: type the disk names (or `--yes`). badblocks runs with `-b 4096` (bigger when
the disk has more than 2^32 blocks) and `-c 1024`. Fails on: a failed SMART test,
bad blocks, reallocated/pending/uncorrectable/media error counters that grew, or SMART
overall FAILED. No SMART (USB bridge, loop): badblocks only, with a note. `--quick`
skips the long test. Result in the history (`kind: burn-in`); `--json` progress and
result lines; exit 0 passed, 2 failed, 3 could not run. Ctrl-C stops badblocks (run
it in tmux/screen).

## 8. Backend commands

Each backend gets the commands people actually use, in its own words. What bp adds
over the native tool:

- **Disk safety**: refuses disks that are mounted, part of any array, or carry
  signatures, unless `--force`. It checks against what is actually active (pools,
  md arrays, mounts, `wipefs -n`), not the filesystem type label alone, since stale
  labels are common.
- **Stable names**: everything it writes uses `/dev/disk/by-id/...`.
- **Persistence**: writes the config the backend needs to survive a reboot
  (`mdadm.conf` + initramfs update, `/etc/fstab` by UUID, `snapraid.conf`, mergerfs
  fstab line), so a "working" setup doesn't vanish on reboot.
- **Preview**: `--dry-run` prints the exact commands and file edits.

| Backend | v1 commands |
|---|---|
| `bp zfs` | `ls` (POOLS, DATASETS, then VOLUMES sections), `volume create NAME --size S [--sparse] [--block-size B] / ls / resize NAME SIZE [--shrink] / destroy [-r] / clone SNAP NEW` (zvols, block devices at /dev/zvol/..., for VM disks and iSCSI; `dataset` is for filesystems only, and each points to the other when given the wrong kind; shrinking needs `--shrink` and a typed name; clones of volumes get no mount/share properties), `pool create / destroy / import / export / add / attach / replace / expand / ls / status` (`ls` one line per pool like `zpool list`, `status` the full vdev/error/scrub view), `dataset create / destroy / set / get / ls / clone / promote` (snapshots are generic, section 9a; clone and promote are ZFS-only, see there) |
| `bp mdadm` | `create`, `ls`, `detail`, `add`, `fail`, `remove`, `replace OLD NEW`, `grow --raid-devices N / --level L / --max-size / --filesystem` (see "Replacing and growing" in section 9), `stop`, `assemble`, `destroy` (stop, zero superblocks, drop the mdadm.conf and fstab lines) |
| `bp lvm` | `ls` (VOLUME GROUPS, LOGICAL VOLUMES), `vg create / extend / reduce / ls / destroy` (create and extend: `pvcreate` + `vgcreate`/`vgextend` on free disks, md arrays or open LUKS volumes, with a no-redundancy warning for anything not on md; reduce: only an empty PV, else points to `pvmove`, then `pvremove`; destroy: LVs unmounted and their fstab lines removed, `vgremove -f`, `pvremove`; needs `-r` when it holds LVs), `lv create VG NAME --size S\|100%FREE [--fs] [--mount]` (format and mount like `bp disk format`; asked at a terminal) `/ --thin-pool / --thin POOL`, `lv resize VG/LV SIZE\|max` (grows the filesystem on it; after the LV is picked the size question names its size and whether it can shrink; XFS/Btrfs only grow and the refusal says so; ext4 or empty LVs shrink with a typed name at a terminal, a mounted ext4 is unmounted, shrunk with `lvreduce -r` and mounted again; scripts or `--yes` need `--shrink`), `lv remove` (unmounts, fstab; a thin pool with thin LVs needs `-r`), `lv ls` (with an FS column), `pv ls`, `pvmove PV [TO]` (progress; refused when the other PVs lack room). No LVM RAID, see below. Built 2026-12-17 |
| `bp btrfs` | `create` (one or more disks, with data/metadata profiles), `device add / remove / replace`, `balance`, `resize`, `subvolume create / delete / ls`, `mount`, `destroy` (unmount everywhere, drop its fstab lines, wipe the signature on its devices; `--keep-labels` only unmounts and forgets; on md the array stays) |
| `bp mergerfs` | `create MOUNT BRANCH...` (with policy), `branch add / remove` (add takes a bare disk too: bp formats and mounts it first), `ls`, `destroy` (unmount the pool and drop its fstab line; the branch disks and their files stay). As built: branches must be mount points on distinct devices and in no other pool; the pool is one fstab line `B1:B2 MOUNT fuse.mergerfs defaults,allow_other,cache.files=off,category.create=POLICY,minfreespace=SIZE,fsname=mergerfs-NAME` (`--policy` default `mfs`, `--min-free` default auto: 4G, or 5% of the smallest branch when less, since mergerfs refuses new files on a branch with less free space and small disks then take none (`bp check` warns about such a pool); `--options` adds more; no `nofail`, which mergerfs 2.33 on Ubuntu 24.04 refuses). Branch add/remove rewrite that line and change a mounted pool live through `MOUNT/.mergerfs` (`setfattr`), with no unmount; removing the last branch is refused (use destroy), as is a branch that comes from a glob. Pools mounted by hand (not in fstab) are listed and can be destroyed, not edited. SnapRAID is pointed at when it protects the pool's disks. `ls`: POOLS (mount, state, policy, branches, size, free), then BRANCHES (device, fs, size, free) |
| `bp snapraid` | `init` (writes `snapraid.conf` from data and parity disks), `disk add` (a mount point, or a bare disk bp formats and mounts first), `sync`, `scrub`, `fix`, `status`, `diff`, `destroy` (remove `snapraid.conf`, the parity and content files and its schedules; data disks untouched) |

LVM redundancy comes from mdadm: to build redundant LVM, bp puts the volume group on
an md array (`bp mdadm create`, then `bp lvm vg create` on it), the common mdadm + LVM
stack. bp doesn't create LVM's own RAID (`lvcreate --type raid1/5/6`): it would be a
second way to do what md already does, with its own repair steps. A volume group
straight on one or more disks is allowed, with a "no redundancy" warning, like a ZFS
stripe. LVM made elsewhere, LVM RAID included, is still shown by `bp ls` and checked by
`bp check`.

How the first backend commands behave (milestone 3):

- **Disk safety**: a device that is in use (array member, mounted, swap, or holding
  md/device-mapper devices, also through its partitions) is always refused, `--force`
  or not. Old signatures (`wipefs`, lsblk labels) are refused unless `--force`, which
  adds `wipefs -a` steps to the plan. Mixed sizes and HDD+SSD mixes are warnings.
- **Confirmation**: changes that erase data (create, add, destroy) list what they
  erase and ask you to type the array name; without a terminal (scripts, `--json`)
  they need `--yes`. Every destroy asks, even one that keeps the data (mergerfs
  destroy keeps the files on the branches). `-n/--dry-run` and
  `-y/--yes` are global flags.
- **Unmounting** (wiping a disk needs it unmounted): `bp disk
  unmount DISK` unmounts what is mounted from a data disk or partition (deepest
  first) and drops its fstab lines (by UUID, or by mount path), so it stays unmounted
  after a reboot; the files stay. Same refusals as mount. When a mount is busy the
  plan warns with what uses it (`sleep (pid 2740)`, from /proc: cwd, root, open
  files; without root only your own processes). `bp disk wipe` warns the same way.
  In bp configure a disk's filesystem in VOLUME has Unmount (or Mount), and wiping a
  mounted disk checks with `--unmount`, so the window lists the mounts it unmounts
  and the typed name confirms them.
- **Mounting a disk as it is** (2026-12-18): `bp disk mount DISK [PATH]` mounts the
  filesystem a disk already has (the disk itself, or its only partition with one;
  name a partition when there are several) at PATH or the next free `/mnt/diskN`,
  with an fstab line by UUID (`defaults,nofail`; Btrfs `noatime,nofail`). It never
  writes to the disk, so it needs no confirmation. It refuses the system's disk, array
  members, a filesystem that is already mounted (says where) or already in fstab, and
  a path in use. The mergerfs and SnapRAID pickers list such unmounted disks under
  "not selectable" with this command. lsblk without udev misses filesystems, so bp
  asks blkid then.
- **Wiping a used disk**: `bp DISK create` pickers list only free
  disks; data disks that hold partitions, a filesystem or old labels are listed under
  "not selectable" with the reason and `bp disk wipe DISK`. `bp disk wipe` refuses the
  system's disk (a partition at /, /boot, /boot/efi, /usr, /var, /home, or swap), any
  array member (take it out first), and a disk holding LVM or md (their own destroy).
  Mounts are listed in the confirmation and the typed disk name covers them; scripts and `--yes` need `--unmount`. It unmounts (deepest first),
  drops their fstab and crypttab lines (by UUID), closes LUKS mappings, runs `wipefs
  -a` on each partition and on the disk (which clears the partition table), and with
  `--zero` writes zeros over the whole disk. Confirmed by typing the disk name; scripts
  need `--yes`. An already empty disk is "nothing to do".
- **Destroying something that still holds volumes**, for every
  `destroy` (built: `zfs pool`, `zfs dataset` (children and snapshots), `mdadm`,
  `btrfs`, `luks`; later: `lvm vg` and any new one): at a terminal the
  plan lists everything that goes with it under one line with a count and the size
  of the data ("2 datasets and 1 zvol holding 1.2T"), and typing the array name
  once confirms all of it. A note points to the per-volume command ("to remove only
  one dataset, run e.g. bp zfs dataset destroy tank/media"); there is no menu to
  pick single volumes. Without a terminal, or with `--yes`, it refuses unless
  `-r/--recursive` is given. Mounted things are still refused (unmount first).
  `snapraid destroy` and `mergerfs destroy` leave the files on the data disks, so
  they don't ask for `--recursive`.
- **Plans**: `--dry-run --json` prints `{"version":1,"dry_run":true,"plan":{action,
  changed, steps, warnings, destroys, notes}}`; steps are `run` (argv), `mkdir`,
  `append_line`, `remove_lines`, `append_output`. A finished change prints the same
  plan with `"type":"result"`. A failed step stops the run and says which steps
  already ran (nothing is rolled back).
- **Idempotent**: creating a pool, md array, Btrfs filesystem, dataset or subvolume
  that already exists exactly as asked exits 0 with `changed: false`; with other
  disks or values it exits 1 and says so.
- **ZFS defaults** for `pool create`: `ashift=12`, `compression=lz4`, `xattr=sa`,
  `acltype=posixacl`, `relatime=on`, each overridable with `-o`/`-O`. `pool add`
  runs `zpool add -n` first so a mismatched replication level is refused up front,
  and never adds a single disk to a raidz or mirror pool, even with `--force` (the
  whole pool would depend on that disk); it points to `pool attach`.
- **Growing a vdev** (backends keep their own verbs): `bp zfs pool
  attach POOL [VDEV] DISK` runs `zpool attach`. On a raidz it widens the vdev by one
  disk (OpenZFS 2.3+, pool feature `raidz_expansion`; refused with the reason
  otherwise, and `zpool upgrade` is left to the user since it is one way); on a mirror
  it adds a copy; on a single-disk vdev it makes a two-way mirror. VDEV is a vdev name
  or a disk in it, and can be left out when the pool has one data vdev. The new disk
  must be at least as big as the vdev's smallest; much bigger warns that the rest goes
  unused. dRAID is refused. The md equivalent is `bp mdadm add` then `bp mdadm grow
  --raid-devices N`; Btrfs is `bp btrfs device add` then `bp btrfs balance`.
- **mdadm**: `create` appends `mdadm --detail --brief` to mdadm.conf (Debian's
  `/etc/mdadm/mdadm.conf`, else `/etc/mdadm.conf`) and rebuilds the initramfs
  (`update-initramfs`, `dracut` or `mkinitcpio`). `fail` refuses on an already
  degraded array without `--force`; `remove` only takes failed or spare members.
- **Btrfs**: bp chooses the filesystem UUID (`mkfs.btrfs -U`) so the fstab line is in
  the plan; mounts go into fstab by UUID with `noatime` (`--no-fstab` on `mount`).
  Subvolumes are created at the top level, through a temporary
  `/run/blockplane/btrfs-UUID` mount when only subvolumes are mounted. `balance`
  without a profile is a light balance (`-dusage=50 -musage=50`). A single-device
  Btrfs is not an array in `bp ls`, but `bp btrfs` finds it by label (to add a
  second device, for example).

`bp snapraid sync` has safety thresholds like snapraid-runner: it runs `diff` first and
stops if more files than the limit were deleted or changed (`--max-deleted`, default
50, `--max-changed`, also settable in the config). `--force` goes past them, and past
SnapRAID's own "a whole disk is now empty" guard (`--force-empty`).

**SnapRAID as built** (2026-12-16): `init --data PATH... --parity PATH...` writes
`/etc/snapraid.conf` (parity files `PATH/snapraid.parity`, `2-parity`, ...; content
files in `/var/snapraid` and on each data disk; data disks named d1, d2, ...; the usual
excludes). Every path must be a mount point (so parity never lands on the system disk
because a disk didn't mount), each on its own device; a parity disk smaller than the
largest data disk is refused without `--force`, ext4 parity over 16 TiB always.
`disk add PATH [--parity]` appends a data disk or the next parity level. `scrub`,
`fix -e` and plain `fix` (which puts files back as they were at the last sync, so it
asks to type `fix`), `status` and `diff` (`--json` gives the counts) wrap SnapRAID with
its output shown live. `fix -e` refuses when a data or parity disk isn't mounted. The
schedule tasks `snapraid-sync` and `snapraid-scrub` (with `percent` and `fix`) run these
commands. `destroy` removes the config, parity and content files.

Typical setups:

```console
# ZFS mirror
bp zfs pool create tank mirror sdf sdg

# mdadm raid5 with btrfs on top
bp mdadm create md0 --level 5 sdd sde sdh sdi
bp btrfs create md0 --label data --mount /srv/data

# mergerfs + snapraid
bp disk format sdj --fs xfs --mount /mnt/disk1     # and disk2, disk3, parity1
bp mergerfs create /mnt/storage /mnt/disk1 /mnt/disk2 /mnt/disk3
bp snapraid init --data /mnt/disk1 /mnt/disk2 /mnt/disk3 --parity /mnt/parity1
```

## 8a. Partitions, filesystems and encryption

These are layers, not arrays: they sit under an array (LUKS on each member disk) or
on top of one (ext4 on an md array or LV). `bp ls` shows them on the array's line,
for example `md0  mdadm raid5 → luks → lvm vg0`.

**Partitioning** (`sgdisk`/`sfdisk`): `bp disk partition DISK --table gpt --part
SIZE:TYPE ...`, GPT only, 1 MiB aligned. `bp disk format` is the common shortcut: one
partition, a filesystem, a mount.

**Filesystems**: `bp fs format TARGET --fs ext4|xfs|btrfs|vfat [--label L] [--mount
PATH]`, where TARGET is a disk, partition, md array, LV or open LUKS device. Mounts go
in fstab by UUID (`nofail` for data disks, so a dead disk doesn't stop boot). Also
`fs mount / unmount / resize` (grow online for ext4/XFS/Btrfs; shrink only ext4,
offline) and `fs ls`.

Default filesystem: **XFS** when `--fs` is left out (`bp fs format`, `bp disk format`),
as RHEL does; `--fs ext4` is always available and is the choice for a volume you may
want to shrink later (XFS can only grow). ext4 data disks for mergerfs are made with
`-m 0`, so no 5% is reserved for root. ext4 can't hold a file over 16 TiB, and a
SnapRAID parity file is as big as the largest data disk: bp refuses ext4 for a parity
disk larger than 16 TiB (`bp fs format`, `bp disk format`, `bp snapraid init` and
`disk add`) and says to use XFS.

**LUKS** (LUKS2 via `cryptsetup`):

```text
bp luks format TARGET [--key NAME | --key-file F]  encrypt a disk, partition, md array or LV
bp luks open NAME | --all                unlock (and mount what fstab has on it)
bp luks close NAME
bp luks key create NAME [--passphrase]   a key in bp's store, /etc/blockplane/keys
bp luks key ls                           stored keys and the volumes using them
bp luks ls                               locked/unlocked, cipher, key slots
bp luks destroy NAME                     close, erase the key slots and header (data unreadable)
bp luks key add|remove|change NAME
bp luks header backup NAME -o FILE       strongly suggested after format
```

- Unlock at boot via `/etc/crypttab`: passphrase prompt, key file (0600, path only;
  bp never stores keys in its config), or TPM2/FIDO2 with `systemd-cryptenroll`.
- As built (2026-12-16): `format` checks the device like every create, picks the
  UUID up front, opens it as `DEVICE_crypt` (`--name`) and adds a `nofail` crypttab line
  (`--no-open`, `--no-crypttab`). bp never reads a passphrase: without `--key-file`,
  cryptsetup asks on the terminal itself, and without a terminal bp refuses up front.
  `ls` reads key slots and cipher from `cryptsetup luksDump --dump-json-metadata`.
  `key remove` refuses the last key slot and the key crypttab unlocks with; `close`
  and `destroy` refuse while something on it is in use; `header backup` writes a 0600
  file and refuses to overwrite one. `destroy` runs `cryptsetup erase`, `wipefs` and
  drops the crypttab line.
- **Unlock modes**. Boot never waits for a person:
  - *Plain key* (`bp luks key create media`, then `format --key media`): a 64-byte
    random file, `/etc/blockplane/keys/media.key`, root only (0400, dir 0700).
    crypttab `NAME UUID=U KEYFILE luks,nofail`: unlocks at boot with no prompt.
  - *Passphrase-protected key* (`key create vault --passphrase`, then `format --key
    vault`): the random key is stored encrypted as `vault.key.enc` (`openssl enc
    -aes-256-cbc -pbkdf2 -iter 600000`; openssl asks the passphrase itself, bp never
    sees it). crypttab `NAME UUID=U .../vault.key.enc luks,noauto,nofail`: not unlocked
    at boot. `bp luks open NAME` or `bp luks open --all` decrypts each key once into
    `/run/blockplane` (tmpfs, 0700), opens every volume that uses it, then shreds the
    copy (a failed run can leave it there until reboot).
  - *Passphrase only* (no key): crypttab `none luks,noauto,nofail`, also never asked
    at boot; `bp luks open` asks.
  - With a key, the drive's own passphrase is added as a backup key slot (cryptsetup
    asks it twice; `--no-passphrase` skips it; without a terminal bp warns and skips).
  - After opening, `bp luks open` mounts the fstab entries on the volume. Filesystems
    bp mounts on a `noauto` LUKS volume (`bp btrfs create/mount/subvolume create
    --mount`, later `bp fs`) get `noauto,nofail` in fstab, so a locked volume never
    stalls boot either.
- Whole stacks can be created encrypted: `bp mdadm create ... --luks` (LUKS on each
  member or on the array, chosen with `--luks-per-disk`), `bp snapraid` data disks
  with `bp disk format --luks`.
- Replacement understands it: a new disk going into an encrypted array is
  LUKS-formatted with the same key source first, and crypttab is updated.
- `bp check` reports volumes that are locked or missing from crypttab.

**ZFS native encryption**: `bp zfs dataset create --encrypt [--key-file F | --prompt]`,
`bp zfs key load / unload / change`. bp shows which datasets are encrypted and whether
their keys are loaded.

## 9. Repair and scrub

Repairing an array is what you do in a hurry, and every backend does it differently.
So repair is generic: the same commands for every array, and bp runs the right
native steps. Every repair command shows its plan first (or with `--dry-run` only),
then follows the resilver/rebuild with progress.

```text
bp repair ARRAY [--dry-run]               diagnose and walk through the fix
bp disk offline ARRAY DISK                take a member out on purpose (before pulling it)
bp disk online ARRAY DISK                 bring it back; resync what changed
bp replace ARRAY OLD NEW                  swap a disk (OLD may already be gone)
bp rebuild ARRAY [--follow]               show or follow a resilver/rebuild/fix
bp scrub ARRAY [--follow]                 start the backend's scrub
```

### Built 2026-12-20 (generic repair)

- `bp replace ARRAY OLD NEW` runs `bp zfs pool replace`, `bp mdadm replace` (also for
  LVM, Btrfs or LUKS on md), `bp btrfs device replace` (OLD may be `missing`), the LVM
  sequence below, or `bp snapraid disk replace` (OLD = the slot's name, mount path or
  disk). mergerfs without SnapRAID is refused (nothing to rebuild from). After a ZFS,
  md or Btrfs replace, bp waits a few seconds for the resilver/recovery/copy and prints
  its progress line with `bp rebuild ARRAY --follow`; an md array still degraded and
  idle gets `echo recover > /sys/block/mdX/md/sync_action`; nothing running after
  ~12 s while still degraded: says so, exit 2.
- `bp snapraid disk replace OLD NEW [--fs]`: unmount OLD's directory, drop its fstab
  line, format NEW there (fstab by UUID, nofail, mounted), `snapraid -d NAME fix`, and
  for a data disk `snapraid -d NAME -a check`. Note: files changed since the last sync
  can't come back; `bp snapraid sync` when done. Confirm word: the new disk.
- LVM straight on disks: `vgextend VG NEW`, `pvmove OLD NEW`, `vgreduce VG OLD`.
- `bp disk offline|online ARRAY DISK`: ZFS `zpool offline|online`; md `--fail` +
  `--remove` (the label stays, so online is `bp mdadm add` and a bitmap resync);
  mergerfs branch remove/add; Btrfs refused with a pointer to `bp btrfs device remove`.
- `bp rebuild [ARRAY] [--follow]`: resilver % and time left from `zpool status`,
  `/sys/block/mdX/md/sync_*`, `btrfs replace status -1`; `--follow` exits 0 done, 2
  errors, 1 could not tell; `--json` progress lines.
- `bp repair ARRAY` prints the array, its `bp check` findings, then either "a rebuild is
  running", "bp can't fix this: ..." (exit 2), "Nothing to repair", or numbered steps:
  - ZFS: offline member -> online; faulted/unavail/removed/degraded -> replace; then
    `zpool clear` once the resilver ends. Errors on a healthy pool -> clear + scrub.
    A faulted pool is explained, not touched.
  - md: faulty -> replace; an empty slot -> `bp disk online` for a disk that still has
    this array's label (taken out with `bp disk offline`), else `mdadm --add` of a free
    disk. Not running -> points to `bp mdadm assemble`.
  - Btrfs mounted degraded -> replace `missing`; not mounted -> explained.
  - mergerfs + SnapRAID: an unmounted slot -> snapraid disk replace (note: mount it
    instead if the disk is fine). mergerfs alone and plain LVM with a PV missing:
    explained (no redundancy).
  - The new disk: free (no labels), at least the member's size (or the largest working
    member's), same kind (HDD vs SSD/NVMe), SMART not failed; passing SMART first,
    then smallest. With more than one, a terminal asks which. None fits: the step
    says what is needed, exit 1.
  - Asks `Step N: ...? [Y/n]` before each step (the native command's typed confirm
    follows for erasing the new disk); no terminal needs `--yes`; `-n` prints each
    step's plan; follows the rebuild after; `--json` = the diagnosis only.
- A Btrfs RAID filesystem with one device left (mounted -o degraded) is an array, not
  a standalone volume.
- bp configure start screen: Repair on an array that isn't healthy (the confirm window
  shows the diagnosis; it runs `bp repair ARRAY --yes`); disk menus use `bp disk
  offline|online` and Replace opens a menu of blank disks big enough (`bp replace`),
  also for LVM PVs and SnapRAID slots; a running resilver/rebuild shows in the status
  line.

### Replacing and growing: the backend commands (built 2026-12-17)

Backends keep their own verbs; the generic `bp replace` / `bp repair`
above will call these. Each shows its plan and refuses a new disk smaller than the one
it replaces.

| | zfs | mdadm | btrfs |
|---|---|---|---|
| replace | `bp zfs pool replace POOL OLD NEW` (`zpool replace`; OLD may be gone) | `bp mdadm replace ARRAY OLD NEW`: a working OLD is copied first (`--add` + `--replace --with`), then marked failed for `bp mdadm remove`; a failed OLD is removed and NEW added (rebuild). raid0/linear refused | `bp btrfs device replace FS OLD\|missing NEW` (`btrfs replace start -r`, background) |
| use bigger disks | `bp zfs pool expand POOL` (`zpool online -e` per disk, only when EXPANDSZ > 0; note about `autoexpand`) | `bp mdadm grow ARRAY --max-size`, which also grows what is on it | `bp btrfs resize FS` (`btrfs filesystem resize DEVID:max` for each device with room) |
| more disks | `bp zfs pool attach` (raidz widen, mirror copy) | `bp mdadm add` then `grow --raid-devices N` (refused without enough spares; note to run `grow --filesystem` once the reshape ends) | `bp btrfs device add` then `balance` |
| other | | `grow --level L` (e.g. 1 -> 5, 5 -> 6; 5 -> 6 takes one more disk from the spares), `--backup-file` passed through | |

"Grows what is on it" (`grow --max-size`, `grow --filesystem`): XFS `xfs_growfs` (mounted),
ext4 `resize2fs` (`e2fsck -f -p` first when unmounted), Btrfs `filesystem resize
DEVID:max` (mounted), LVM PV `pvresize`, open LUKS `cryptsetup resize` then what is on it.

**Bare disks**: `bp disk format DISK [--fs] [--mount]` makes one GPT
partition (`sfdisk`), the filesystem (`--fs`, alias `--type`; when the disk was picked, the filesystem (numbered menu: xfs, ext4, btrfs; bp configure's Format action has the same menu) and mount point are asked next) with a UUID bp chose, and with `--mount` a `nofail`
fstab line by that UUID and the mount. Old signatures are erased after the typed disk
name (anything in use is refused). `bp mergerfs branch add` and `bp snapraid disk add`
list bare disks next to mounted ones; picking one (or naming a disk) runs that format
first with its own confirmation (at a terminal the filesystem and mount point are asked; `--fs`, `--mount`, default the next free
`/mnt/diskN`; ext4 made with `-m 0`; an ext4 parity disk over 16 TiB is refused before
anything is formatted). Custom layouts (`bp disk partition`) come later.

### What runs per backend

| Step | zfs | mdadm | btrfs | mergerfs + snapraid |
|---|---|---|---|---|
| offline | `zpool offline` | `--fail` then `--remove` | not per device: bp says to unmount, or `device remove` if there is room | unmount the branch, drop it from mergerfs |
| online | `zpool online` (resilvers changes) | `--re-add` (bitmap resync) or `--add` (full rebuild) | mount again; `device add` if removed | mount, add the branch back, `snapraid diff` |
| replace | `zpool replace` | `--add NEW`, `--fail`/`--remove OLD` (or `--replace` while OLD still works), update `mdadm.conf` | `btrfs replace start` (or `device add` + `device remove missing`) | format NEW, mount at the old path, fstab, `snapraid fix -d NAME`, `snapraid check` |
| rebuild progress | resilver % from `zpool status` | `/proc/mdstat` | `btrfs replace status` | `snapraid fix` output |
| after | `zpool clear` once healthy | update `mdadm.conf`, initramfs | `btrfs scrub` suggested | `snapraid sync` |

LVM on md is repaired in the md array below it (the mdadm column). A volume group
straight on disks has no redundancy: replace moves data off the old disk with
`pvmove`, then `vgreduce`. For LVM RAID made elsewhere, `bp check` reports it and
`bp repair` points to `lvconvert --repair` without running it.

`bp repair ARRAY` looks at the array's state (`bp check` findings), says what is wrong
in plain words, and proposes the steps from the table: for example "sde has failed;
free disk sdf (4.0T, HDD, healthy) fits; replace sde with sdf, then clear errors". It asks
before each step that changes anything. Things it can't fix (two failed disks in a
raidz1, a pool that won't import) it explains rather than attempting.

### Hot spares

Only the backends' own spares (a bp-wide spare pool shared by every
array, `bp spare` and automatic replacement were dropped as too fancy for now):
`bp zfs pool add POOL spare DISK` (ZED starts the resilver), `bp mdadm add` on a
healthy array (mdadm rebuilds onto it). Btrfs and SnapRAID have no spares; a failed
disk there is replaced with the backend's replace command. `bp repair` suggests a
suitable free disk (size at least the member's, same kind SSD/HDD, healthy SMART).

### Scrub

`bp scrub ARRAY` starts `zpool scrub`, an md `check`, `btrfs scrub`, or `snapraid scrub`,
and records the result in history. `--follow` shows progress until it finishes.

Built 2026-12-17 (in the Maintain group):

```text
bp scrub                         every array: SCRUB (idle / scrubbing 37% / busy) and LAST
bp scrub ARRAY... [--follow]     start; ZFS, md and Btrfs run in the background
bp scrub --all [--follow]        every array that has something to scrub
bp scrub ARRAY --stop            zpool scrub -s, md idle, btrfs scrub cancel
```

- Progress: `zpool status` (% done), `/sys/block/mdX/md/sync_completed`, `btrfs scrub
  status -R` (bytes scrubbed against the filesystem's used space). SnapRAID's scrub runs
  in the foreground with its own output, then `snapraid status` gives the error count.
- `--follow` exit code: 0 no errors, 2 errors found, 1 it didn't finish (stopped, or
  the array was busy with a resync/resilver, which bp won't start a scrub over).
- History (`/var/lib/blockplane/history.jsonl`): a `scrub` line when one starts and when
  a followed one ends (status started/finished/stopped, errors). `bp check` uses it for
  md and Btrfs: last scrub age against the limit, Btrfs errors; with nothing recorded
  it says so as INFO (not a warning, so arrays made before bp don't all turn yellow).
  ZFS keeps using the pool's own scrub record.
- Nothing to scrub: an LVM VG (scrub the md array under it), mergerfs without SnapRAID,
  md raid0/linear, an unmounted Btrfs; bp says why.

## 9a. Snapshots

Generic, but only for what is the same on every backend that has snapshots: taking
them, rolling back, retention, and a writable clone. Anything
deeper (send/receive, promote, holds) is backend-native (`bp zfs ...`). Other backends
(md with ext4/XFS, mergerfs) have no snapshots; LVM thin snapshots may come later.

Every command names the backend and the target, in one form only; bp never guesses
which backend a name belongs to:

```text
bp snapshot                                      list the snapshot targets (same as `targets`)
bp snapshot targets [--json]                     every ZFS dataset/zvol and mounted Btrfs subvolume
bp snapshot create BACKEND TARGET [--label LABEL] [-r]
bp snapshot ls [-a | BACKEND [TARGET]] [--json]     -a: every snapshot (bp and other)
bp snapshot rollback BACKEND TARGET@NAME [--destroy-newer] [--yes]
bp snapshot clone [BACKEND [TARGET[@NAME]]] [NEWNAME] [--mount [PATH]] [--share]
bp snapshot destroy BACKEND TARGET@NAME... [--yes]
bp snapshot prune BACKEND TARGET [--label LABEL] [-r] --keep-hourly N --keep-daily N --keep-weekly N --keep-monthly N
```

`BACKEND` is `zfs` (TARGET is a dataset: `tank/media`) or `btrfs` (TARGET is a
mounted subvolume's path: `/srv/data`). A target that doesn't fit the backend is
refused (`zfs /srv/data`, `btrfs tank/media`). `ls BACKEND` without a target lists
every ZFS dataset's, or every mounted Btrfs subvolume's, snapshots; `ls -a` lists
every snapshot of both, each marked bp or other, and plain
`bp snapshot ls` offers "all" as the last entry of its target list, so each target
keeps the same number in every snapshot command's list.

**Pickers**: leave out the target (`bp snapshot create`,
`bp snapshot create zfs`, `bp snapshot prune`, `bp snapshot ls`) and bp shows a
numbered list of targets in the exact form above; leave out the snapshot
(`bp snapshot rollback zfs tank/media`, or nothing at all) and after the target it
shows that target's snapshots, newest first, marked bp or other. After a pick it
prints the full command it is running, so the next time can be typed or scripted.
Without a terminal (piped, cron, `--no-input`, `--json`) bp never waits: it prints the
list and exits 1.

`bp snapshot clone` walks through the rest too: after picking the
target and snapshot it asks the clone's name (Enter keeps the default), whether to
mount it and where (ZFS: Enter mounts where it would inherit; Btrfs needs a path),
and for ZFS whether to keep the inherited NFS/SMB sharing (default no). Flags given
on the command line are not asked again. It then prints the equivalent command and
the plan and asks `Clone now? [Y/n]` (`--yes` and `--dry-run` skip that question).
With the snapshot given in full, nothing is asked.

- Names: `blockplane-<backend>-<label>-<UTC timestamp>` (`tank/media@blockplane-zfs-daily-20261215T030000Z`,
  `/srv/data/.snapshots/blockplane-btrfs-daily-20261215T030000Z`), so a name says what made it. The full word `blockplane` is what marks a snapshot as bp's:
  no other tool uses it, so on Btrfs the name inside `.snapshots/` is enough, with no
  separate list or tag. Prune only counts names with its own backend's word; older
  `bp-...` names from before this are left alone like hand-made ones.
  Snapshots without `--label` get the label `manual`. Scheduled ones use the schedule id
  as their label.
- Retention only ever deletes snapshots bp created (the `blockplane-` prefix, plus the ZFS user
  property `blockplane:managed=on` / the Btrfs location under `.snapshots/`). Snapshots
  made by hand or by other tools are never pruned, and `manual` ones only when
  `--label manual` is asked for. With no `--keep-*` rule, prune deletes nothing.
- Rollback: ZFS rollback past newer snapshots needs `--destroy-newer` (it deletes
  them, as `zfs rollback -r` does). Without it bp lists the snapshots that would be
  destroyed, says every change since the newest is lost too, and suggests backing up
  or `bp snapshot clone` first. With it, the preview still lists each one under
  "destroys". Btrfs has no in-place rollback, so bp unmounts the
  subvolume, moves it aside (`<name>.pre-rollback-<timestamp>`, through a temporary
  mount of the top level), puts a writable snapshot in its place, moves `.snapshots`
  back into it, and mounts it again (from fstab, or by `subvol=`). It refuses when
  fstab mounts it by `subvolid=`, which would still point at the old one. The old state
  stays until you delete it.
- `bp snapshot clone` makes a writable copy of a snapshot beside the original; the
  original and all snapshots stay as they are. ZFS uses `bp zfs dataset clone`
  (section 8, same pool, default name `DATASET-clone-LABEL-STAMP`). Btrfs makes a
  writable snapshot of the snapshot as a new subvolume at the top level beside the
  original (default `SUBVOL-clone-LABEL-STAMP`, through a temporary top-level mount).
  Same default on both: **not mounted and not shared**, because a clone of old data
  showing up on the network by inheritance is a surprise. `--mount [PATH]` mounts it
  (Btrfs needs PATH, and the mount isn't added to fstab), `--share` keeps ZFS's
  inherited sharing, NEWNAME renames it. To just look at old files, the snapshot is
  already readable at `MOUNT/.zfs/snapshot/NAME` (ZFS) or `MOUNT/.snapshots/NAME`
  (Btrfs).
- Backups read snapshots through schedule hooks (section 11, `BP_SNAPSHOT_PATH`).
- Btrfs snapshots are read-only and kept in `<subvolume>/.snapshots/`, which bp makes a
  subvolume of its own (as snapper does), so a rollback moves them all in one rename.
  `bp ls` doesn't list what is under `.snapshots` as volumes.
- ZFS clone and promote are backend-native (`bp zfs dataset clone SNAPSHOT NEW [-o P=V]
  [--mount [PATH]] [--share]`, `bp zfs dataset promote CLONE`), with the usual preview and `--json`.
  A plain `zfs clone` inherits mounting and NFS/SMB sharing from its parent, so old
  data can show up on the network at once. bp's clone is made with
  `canmount=noauto sharenfs=off sharesmb=off` (in the same `zfs clone -o ...`, so there
  is no moment it is exposed) unless `--mount` / `--share` / `-o` say otherwise.
  With `--mount`, bp warns when the mount point is inside a Samba share's `path`.
  Clone gives a writable dataset from a snapshot (to pull files out, or test an old
  state) without touching newer snapshots. Promote swaps the dependency: the origin's
  snapshots up to the clone point move to the clone, so the old dataset can then be
  destroyed or renamed. Running either again when already done is "nothing to do".
  Together they are the way to roll back while keeping newer snapshots; a combined
  `bp snapshot restore --keep-newer` may come later (separate first).
- Later: a full independent copy with `zfs send | zfs recv` (`bp zfs dataset copy`,
  also to another pool), which has no clone/origin dependency but takes the time and
  space of the data; and replication to another host built on the same.
- Schedules and retention live in the config file (section 11):

```json
{ "id": "snap-media", "task": "snapshot", "backend": "zfs", "target": "tank/media", "recursive": true,
  "when": "hourly",
  "keep": { "hourly": 24, "daily": 14, "weekly": 8, "monthly": 12 } }
```

  Each run takes a snapshot, then prunes per `keep` (the same rules as sanoid/snapper:
  the newest snapshot in each hour/day/week/month bucket counts for that bucket).

## 9b. Benchmarks

`bp bench TARGET` runs a basic, repeatable benchmark with `fio`, the standard tool (an
optional dependency; bp says how to install it if missing). bp does not have its own
benchmark engine and does not drive other tools: `dd` and `hdparm -t` only measure
sequential speed, bonnie++/iozone are older and harder to parse, and GUI tools such
as KDiskMark run fio underneath anyway. bp's job is picking sound fio settings and
summarizing fio's JSON.

| Test | fio settings | Shows |
|---|---|---|
| Random read, small blocks | 4K, randread, queue depth 32 | IOPS, latency p50/p99 |
| Random write, small blocks | 4K, randwrite, queue depth 32 | IOPS, latency p50/p99 |
| Sequential read, large blocks | 1M, read, queue depth 8 | MB/s |
| Sequential write, large blocks | 1M, write, queue depth 8 | MB/s |

- TARGET is a mounted volume or array (safe: works on a temporary file inside it,
  removed after) or a raw disk (destructive: refuses a disk in use, needs `--yes`).
- Defaults: 30 s per test, test file 2x RAM so caches (ZFS ARC, page cache) don't
  make the numbers lie; direct I/O where the filesystem supports it.
  `--quick` (10 s, smaller file) for a rough number, `--runtime`, `--size`, `--tests`
  to pick tests. Power users can pass extra fio options (`--fio-args '...'`) or run
  their own job file (`--fio-job FILE`); bp still summarizes the result.
- `--json` gives the numbers; `-o FILE` saves the full fio output. Results are added to
  the history so `bp bench --compare` can show before/after (new disk, new layout).

Built 2026-12-20 (Inspect group): one fio run, a job per test with `--stonewall`,
libaio, 2 s ramp, time based. TARGET: a path, an array or volume name (its mount
point), or a disk (picked when left out). The test file is `.bp-bench.tmp` in the
target, removed after; its size is 2x RAM (`--quick`: 1 GiB) but at most 4/5 of the
free space (a note says when that makes it smaller than 2x RAM). ZFS: `--direct=0`
with a note; other filesystems and disks `--direct=1`. A raw disk: write tests only on
a free disk (typed name or `--yes`); read-only tests (`--tests randread,read`) use
fio `--readonly` and work on a disk in use. Table: TEST, IOPS, MB/s, LAT p50, LAT p99;
`--compare` (last run on the same target from the history) or `--compare FILE` (a
saved `--json` result) adds CHANGE (IOPS for 4K, MB/s for 1M). `--fio-args` are split
on spaces and added before the jobs; `--fio-job FILE` runs that file and summarizes
each job. `-n` prints the fio command.

## 9c. `bp compare`

Answers "what changed since last time?".

- `bp ls --json > before.json` saves the state; later `bp compare before.json` compares
  the current state with it: arrays added or gone, health changes, disks added,
  removed or swapped (by serial/by-id, so a renamed `sdc` is not a change), members
  changing state, volumes added or removed, size and usage changes beyond a threshold.
- `bp compare a.json b.json` compares two saved files instead of the live state.
- The kind of file is read from the JSON itself: two `bp bench --json` results are
  compared as a benchmark (IOPS, MB/s, latency, with % change).
- Exit codes: 0 no differences, 1 differences found (so it fits cron or CI), 2 the
  files can't be compared (different JSON versions or kinds). `--json` gives the
  differences as data; `--ignore usage` skips size/usage changes.

This is why the `ls --json` output is versioned and kept stable.

## 10. Scripting, Ansible and front ends

No Ansible code in v1. Instead every command is easy to call from anything:

- `--json` on every command. Output is a stable, documented schema with a `version`
  field.
- `--dry-run` on every change.
- Changes are idempotent where it makes sense: creating something that already exists
  exactly as asked exits 0 with `"changed": false`; if it exists but differs, exit 1
  and say how.
- Exit codes: 0 success, 1 error, 64 usage error (`EX_USAGE`); `check` uses 0–3 as in
  section 6.

From Ansible that is `ansible.builtin.command` with `changed_when` on the JSON. A small
Ansible module can come later if it proves worth it.

### `bp config export` (built 2026-12-18)

`bp config export [-o FILE] [--no-snapshots]` writes everything bp knows about this
box as one JSON document (stdout without `-o`). Read-only. Top-level keys, in order:

| Key | What |
|---|---|
| `version`, `kind` | JSON schema version; `"blockplane-export"` |
| `bp_version`, `host`, `time` | bp version with commit, hostname, when (UTC) |
| `arrays` | as in `bp ls --json`: backend, layout, members (with by-id, model, serial), volumes, health |
| `standalone_volumes` | filesystems on disks no array uses |
| `disks` | every disk: by-id, size, kind, model, serial, WWN, firmware, partitions, what uses it |
| `zfs` | `pool_properties` and `dataset_properties` set on purpose (source local) |
| `snapshots` | every ZFS and Btrfs snapshot (null with `--no-snapshots`) |
| `scrubs` | each scrubbable array's last scrub and errors |
| `luks.keys` | bp's key store: name, path, passphrase-protected or not. Never key material |
| `config` | `/etc/blockplane/config.json` as it is (schedules, check limits) |
| `files` | text of fstab, crypttab, mdadm.conf, snapraid.conf (whichever exist) |
| `notes` | what bp couldn't read |

Uses: a record of how the box is built (keep it in git, diff it after changes),
documentation, and rebuilding the same layout on new disks by reading it. No disk
selectors or matching rules: members are the exact by-id paths.

### `bp config script` (built 2026-12-18)

`bp config script FILE [-o OUT]` turns an export into a shell script of plain `bp`
commands that rebuild the same storage. Nothing runs: you read the script, change disks
or paths where needed, and run it yourself. Each `bp` command keeps its own checks and
asks before it erases a disk (`-y` after `bp` skips that).

- Blocks, each under a `# ==== ... ====` header with blank lines between: one per array
  with everything that belongs to it (the create, its datasets/zvols with their local
  properties, subvolumes and LVs with size, filesystem and mount, then the schedules
  whose target is in that array), then "Schedules for every array" (no target or
  `all`), then filesystems on single disks (listed, not made yet).
- Dependency order: md arrays first (LVM and Btrfs may sit on them), then ZFS, Btrfs,
  LVM, others.
- What this box already has (by name: arrays, volumes, schedule ids) is written as
  `# already on this box: bp ...`, so running the script again does nothing new.
  Removing or changing what exists is never in the script.
- Disks are the members' by-id paths from the file. A `# note:` line flags a by-id that
  isn't on this box and a member with no by-id (loop devices, some VMs), which falls
  back to its old /dev name. Edit the script (or the JSON) to use other disks.
- Commented out with a note: arrays that held the old box's system (/ or /boot),
  LVM on LUKS (key material isn't in the export; format/open first), mergerfs +
  SnapRAID (not generated yet) and schedules whose array the script doesn't make.
  Schedule fields `bp schedule add` doesn't take get a note to add them by hand.
- Never used: the records in the export (disks, snapshots, scrubs, the copied fstab,
  crypttab, mdadm.conf, snapraid.conf). Each bp command writes its own fstab, crypttab
  and mdadm.conf lines. Pool feature flags aren't set back (their value is a state).
- `set -e`: the script stops at the first failing command; fix it and run the rest
  (lines already done show up as "already on this box" when you make the script again).

The same contract lets a front end sit on top later without its own storage logic. The
planned one (section 12c) is a web UI that works as a **Cockpit plugin**, calling `bp`
through `cockpit.spawn()`, and standalone through `bp web`:
`bp ls --json` / `bp check --json` for views, `--dry-run --json` to show the plan
before a confirm button, the real command to apply. For that to work, v1 commits to:

- A versioned JSON schema per command, documented in `zdocs/`, with breaking changes
  only on a version bump (the `version` field lets a front end refuse what it doesn't
  understand).
- `--dry-run --json` returns the plan as data: the commands and file edits bp would
  make, plus warnings.
- Long-running commands (`disk check`, `scrub`, `replace`, `burn-in`, `snapraid sync`)
  stream progress as JSON lines (`{"type":"progress",...}`) and end with one
  `{"type":"result",...}` line.
- Errors in `--json` mode are JSON too (`{"type":"error","code":...,"message":...}`) on
  stdout, with the exit code still set.
- Never a prompt in `--json` mode (implies `--no-input`).

## 11. Config file and schedules

`/etc/blockplane/config.json` holds schedules, their hooks and check limits. bp works
without it; only `schedule` needs it.

```json
{
  "version": 1,
  "check": {
    "usage_warning": 80,
    "usage_critical": 90,
    "scrub_max_age_days": 35,
    "snapraid_sync_max_age_days": 2
  },
  "schedules": [
    { "id": "health",        "task": "check",          "target": "all",     "when": "hourly" },
    { "id": "scrub-tank",    "task": "scrub",          "target": "tank",    "when": "*-*-01 02:00" },
    { "id": "smart-short",   "task": "disk-check",     "target": "all",     "mode": "short", "when": "Sun 03:00" },
    { "id": "smart-long",    "task": "disk-check",     "target": "all",     "mode": "long",  "when": "*-*-15 03:00" },
    { "id": "snapraid-sync", "task": "snapraid-sync",  "target": "storage", "when": "daily", "max_deleted": 50 },
    { "id": "snapraid-scrub","task": "snapraid-scrub", "target": "storage", "when": "Sun 05:00", "percent": 8, "fix": true }
  ]
}
```

- `when` is a systemd `OnCalendar` expression.
- SnapRAID auto-repair: a `snapraid-scrub` schedule with `"fix": true` runs
  `snapraid sync`, then `snapraid scrub`, then `snapraid -e fix`, which repairs only the
  blocks the scrub marked bad, from parity. It skips the fix (and reports it) when a
  whole disk is missing or failed: that needs a real rebuild (`bp replace`), not a
  block fix. The sync's `max_deleted` safety limit applies first, as in `snapraid-sync`.
- `bp schedule apply` writes one `blockplane-<id>.service` + `.timer` pair per schedule
  into `/etc/systemd/system`, removes ones no longer in the config, and reloads systemd.
  `--dry-run` shows the files it would write. Running it twice changes nothing.
- Every scheduled task runs a normal `bp` command (`bp scrub tank`, `bp check`), so what
  a timer does is what you can run by hand: the service's `ExecStart=` lines are those
  commands (a snapshot schedule has two: `bp snapshot create ... --label ID` and
  `bp snapshot prune ... --label ID --keep-...`). Timers are `Persistent=true`, so a
  run missed while the machine was off happens at the next boot.
- `bp schedule run ID` starts the service now (`systemctl start`), so it runs exactly as
  the timer would.
- Built so far: the `snapshot`, `check`, `scrub`, `snapraid-sync` and `snapraid-scrub`
  tasks. `scrub` runs `bp scrub TARGET --follow` (`--all` without a target), so the run
  lasts as long as the scrub and fails when it finds errors. disk-check arrives with its
  command; until then the config refuses it.
- After each run, output goes to the journal (systemd keeps it).
- `bp schedule ls` shows each schedule, whether its timer matches the config, next
  run, last run and last result. Until `bp schedule history` exists, past runs are in
  `journalctl -u blockplane-<id>.service`.
- Built 2026-12-17 (schedules shouldn't need hand-edited JSON):
  `bp schedule add [ID] --task T [--target X] [--backend zfs|btrfs] --when W
  [--keep-hourly N ...] [-r] [--max-deleted N] [--percent N] [--fix]` and
  `bp schedule remove ID` (alias `rm`). Each writes the config (other keys such as
  `check` kept, new entries appended) and applies the timers in the same plan, so
  `-n` shows both. At a terminal `add` asks for what's left out: the task (with a line
  each), the target (snapshot targets, or arrays plus `all`), when (the task's
  suggested time, a few presets, or a typed calendar expression), snapshot retention
  as four numbers, and the id (suggested `TASK-TARGET`); then it prints the full
  command. In a script, scrub/check default to `all` and the id to the suggestion.
  `when` is checked with `systemd-analyze calendar`; a duplicate id is refused.

### Hooks and chained tasks

bp manages this box's disks and nothing else. Backups, replication and notifications
(restic, borgmatic, syncoid, ntfy, mail) are other tools; hooks are how they plug in.
This replaces the earlier alert hook idea.

```json
{ "schedules": [
  { "id": "snap-media", "task": "snapshot", "backend": "zfs", "target": "tank/media", "when": "daily",
    "keep": { "daily": 14 },
    "on_success": [ { "run": ["/usr/local/bin/backup-media"], "timeout": "6h" },
                    { "schedule": "verify-backup" } ],
    "on_failure": [ { "run": ["/usr/local/bin/notify", "snapshot failed"] } ] },
  { "id": "verify-backup", "task": "command", "command": ["restic", "check"],
    "max_age": "8d",
    "on_failure": [ { "run": ["/usr/local/bin/notify", "restic check failed"] } ] }
],
  "on_failure": [ { "run": ["/usr/local/bin/notify"] } ] }
```

- **A task can be a plain command**: `"task": "command"` with `"command": [argv]`
  (no shell; write a script for pipes). It runs as root unless `"user"` is set.
- **A schedule without `when`** has no timer: it only runs when chained or by
  `bp schedule run`.
- **`on_success` / `on_failure`** are lists. An entry either runs a command
  (`run`, optional `timeout`, default 1h, optional `user`) or starts another schedule
  (`schedule`). Entries run in order and stop at the first one that fails. The
  top-level `on_failure` is the default for schedules that set none (the old "alert").
- **How it runs.** Each list becomes a unit `blockplane-<id>-on-success.service` /
  `-on-failure.service`, hooked to the task's unit with systemd `OnSuccess=` /
  `OnFailure=` (systemd 249+, Debian 12 has 252). Its `ExecStart=` is
  `bp schedule hook <id> success|failure`, which runs the entries with their
  environment and timeouts and records the results. So hooks don't hold up the task,
  their output goes to the journal under their own unit, and `systemctl status` shows
  them. A chained schedule is started with `systemctl start --no-block`, so it has its
  own unit, journal, hooks and result.
- **What a hook gets** (environment): `BP_SCHEDULE`, `BP_TASK`, `BP_TARGET`,
  `BP_STATUS` (`success`/`failure`), `BP_EXIT_CODE`, `BP_INVOCATION` (journal:
  `journalctl _SYSTEMD_INVOCATION_ID=$BP_INVOCATION`), `BP_RESULT` (path of the task's
  JSON result, the same as its `--json` output). Snapshot tasks add `BP_SNAPSHOT`
  (`tank/media@blockplane-zfs-snap-media-...`) and `BP_SNAPSHOT_PATH` (a readable path: the
  dataset's `.zfs/snapshot/NAME`, or the Btrfs `.snapshots/NAME`), so a backup can read
  a frozen copy. The task's own prune runs before the hooks and never deletes the
  newest snapshot, so the one in `BP_SNAPSHOT` is still there.
- **Config checks.** `bp schedule apply` refuses unknown schedule names in `schedule`
  entries, chains that loop (a → b → a), and relative command paths.

**What bp can and cannot know about a hook.** bp sees only how the hook ended, not
whether it did its job. A backup script that exits 0 after backing up nothing looks
like a success. What bp records for every hook entry, in
`/var/lib/blockplane/schedules/<id>.json` and the journal:

- exit code, or the signal that killed it, or "timed out" (bp stops it after
  `timeout`), and its start time and duration;
- its output, in the journal under the hook unit;
- the result shown by `bp schedule ls` / `bp schedule status ID` beside the task's
  own: `ok, hook 1 failed (exit 3)`. A hook failing never turns a task that worked
  into a failure (the snapshot was still taken), but it is never hidden either.

Checking the work is the hook's job, and the tools it calls already do it: restic and
borg exit non-zero on errors, `restic check` / `borgmatic check` verify the repository,
syncoid fails when the receive fails. Two more guards bp can give:

- **`max_age`** on a schedule: `bp check` warns when the schedule has not succeeded
  (task and hooks) within that time. This catches the failure exit codes can't show:
  the job not running at all (timer disabled, machine off, chain broken).
- **A dead man's switch** outside the box (healthchecks.io-style ping as the last
  hook) is the only thing that also notices the whole box being down; bp's docs
  show it as an example, bp doesn't build it in.

## 12. Interactive mode (keyboard only)

Commands that need choices (which disks, which layout, which mount point) can run as a
small wizard, but the flags are always the real interface:

- Every wizard has a full flag equivalent. Anything you can do in a wizard you can do
  with flags alone, non-interactively.
- A wizard starts only when required arguments are missing **and** stdin is a
  terminal. With `--no-input`, `--json`, in a pipe, under cron/systemd or Ansible, bp
  never waits: it prints the list it would have offered and exits 1 ("no array
  given; add one from the list above").
- Every command walks through what is left out, not just create:
  names are picked from numbered lists (pools, md arrays, Btrfs filesystems,
  datasets, snapshots, subvolumes, members, schedules, disks), new names and paths
  are typed (Enter takes the default shown), several disks are picked as `1 3 4`.
  Only the leftover positionals are asked, never a flag that was given.
- At the end, before running anything, the wizard prints the exact equivalent `bp`
  command with flags, so the setup can be copied into a script or runbook. The
  command's own preview and confirmation (type the name for anything that erases)
  follow as usual.
- Keyboard only: numbered lists, type the number(s) and Enter; Enter alone cancels.
  No mouse handling, so terminal text selection and copy keep working. (A full-screen
  picker with arrows and filtering can come later with `bp tui`.)
- Disk pickers list only disks that pass the safety check (section 8), with size, model
  and serial, so a disk in use can't be picked by mistake.

```console
$ bp zfs pool create
Name of the new pool [tank]:
layout:
  1)  mirror  every disk a copy, 2+ disks
  2)  raidz1  single parity, 2+ disks
  ...
Pick 1-5 (Enter cancels): 1
free disks for mirror (at least 2):
  1)  sdf  4.0T  hdd  WDC_WD40EFRX  WD-WCC4E7654321
  2)  sdg  4.0T  hdd  WDC_WD40EFRX  WD-WCC4E8765432
Pick numbers separated by spaces, at least 2 (Enter cancels): 1 2
  bp zfs pool create tank mirror sdf sdg
(preview, then "type tank to continue")
```

Commands that ask what's missing today: `disk info`, `disk check`, `zfs pool
create|add|destroy|export`, `zfs dataset create|destroy|set|get|clone|promote`,
`mdadm create|detail|add|fail|remove|grow|stop|destroy`, `btrfs create|destroy`,
`btrfs device add|remove`, `btrfs balance|mount`, `btrfs subvolume
create|delete|ls`, every `bp snapshot` command, `schedule run`. Still to come with
their commands: `mergerfs create`, `snapraid init`, `disk format`, `replace`. A
full-screen `bp tui` (browse arrays, run checks, follow progress) can come later on the
same commands, keyboard only too, built with ratatui.

## 12a. Missing tools

bp drives the backends' own tools, and a machine rarely has all of them.

- Each backend knows which programs it needs. A missing one only fails the commands
  that need it; `bp ls` still lists everything else.
- When a missing tool is the reason something can't be shown or done, bp says so with
  the install command for this distribution, found from `/etc/os-release` (apt, dnf,
  zypper, pacman, apk): "disks carry ZFS labels but zpool is not installed; install it
  with: sudo apt install zfsutils-linux".
- `bp doctor` lists every tool with found/missing, the package, what it's needed for,
  one install command for everything missing, and notes where a distribution needs an
  extra repository (ZFS: Debian contrib, OpenZFS repo on Fedora, archzfs on Arch).
- bp never installs packages itself.
- Programs are also looked up in `/usr/sbin` and `/sbin`, which a normal user's PATH
  often lacks on Debian.

## 12b. `bp configure` (first version built 2026-12-18)

The main friendly interface (the TUI comes before the web UI). A
full-screen terminal UI built with **Ratatui** on the **crossterm** backend. A guided setup for people who don't know the backend commands, shaped like the disk
screen of an OS installer: it starts from the disks you have and ends at a working,
mounted, scheduled array. It adds nothing of its own underneath: what it makes is the
same list of `bp` commands you could type, and it shows them before anything runs.

- Start: the disks (size, kind, model, serial, what uses them; disks in use are listed
  as not selectable, with the reason and the `bp disk wipe` hint) and what to do:
  1) new array from free disks, 2) add volumes to an array, 3) add schedules,
  4) show the current layout (`bp ls`).
- New array, one screen per step:
  1. Disks: a table of the free ones; arrows move, Space ticks, Enter goes on.
  2. Backend and layout: only the ones that fit the picked disks, each with usable
     size, how many disks can fail, and one line on what it's good for (ZFS mirror /
     raidz1-3; md RAID 1/5/6/10 with XFS, ext4, Btrfs or LVM on top; Btrfs raid1/10;
     mergerfs + SnapRAID for mixed-size media disks; one disk with XFS or ext4).
     Encryption (LUKS, or ZFS native) is a yes/no here, with the key mode of section 8a.
  3. Volumes and mounts: datasets, subvolumes or LVs with name, size (LVs) and mount
     point; the default is one volume mounted at `/srv/NAME`. Each path is checked
     right away (in use, in fstab, not empty) and asked again if taken.
  4. Schedules: suggested ones already ticked (scrub monthly, check daily, snapshots
     daily keeping 7 for ZFS and Btrfs, SnapRAID sync nightly), each can be dropped or
     changed (`when`, retention).
  5. Review: the plan as the same commented script `bp config script` writes (one
     `# ==== ... ====` block per array, section 10). Then: run it, save it
     (`-o FILE`), go back to a step, or quit.
- Running the plan opens the same confirm window as any action (it
  used to run without one, and `--no-input` then refused anything that erases): bp
  dry-runs the commands, the window lists them and what they erase, the typed disk
  name (or y) confirms, then they run one after another with `--yes`. The first
  failure stops, shows the error, and goes back to the review to go on from there.
- Keyboard only (mouse capture stays off, so terminal text selection and copy still
  work): arrows or `j`/`k` move, Space ticks, Enter goes on, Esc goes back a step,
  `q` quits, `?` shows the keys. Text fields (names, sizes, paths) show their default.
  A help line at the bottom names the keys of the current screen. Nothing changes on
  the box before the review step's run.
- Running happens inside the screen (since 2026-12-20, see the main screen below);
  only commands that ask for a passphrase step aside to the plain terminal.
- Needs a terminal: with no tty, `--no-input` or `--json`, `bp configure` says so and
  points to the backend commands and `bp config script`. A terminal smaller than
  80x24 gets a "make the window bigger" message instead of a broken layout.
- Scripts: `bp -n configure` and `-o FILE` only write the script. There is no
  separate answer file: the saved script is the non-interactive form.
- The setup screens don't destroy, replace, grow or repair; the start screen's Actions
  menus run those commands (see 12b start screen).
- Built from parts that exist: disk safety (`safety::check_new`), the inventory and
  render code of `bp ls`, and the blocks and renderer of `src/ops/script.rs`. Screens
  are plain state plus a draw function, so each step can be tested with Ratatui's test
  backend (render to a buffer, compare text) without a real terminal.
- Version: Ratatui 0.29 with its crossterm 0.28 (default features off, crossterm only).
  Ratatui 0.30 needs Rust 1.86 or newer (0.30.1+ needs 1.88), above bp's MSRV of 1.85
  (Debian 13's rustc); move up when the MSRV does.
- First version (2026-12-18), in `src/ops/configure/` (`mod.rs` state and keys,
  `ui.rs` drawing, `tests.rs`): the new-array path. Layouts offered: ZFS (one disk,
  mirror, raidz1-3), Btrfs (one disk, raid1, raid10), md RAID 1/5/6/10 with LVM (XFS
  or ext4 LVs) or Btrfs on top, and XFS/ext4 on one disk (`bp disk format`). A
  layout whose tool is missing (zpool, mkfs.btrfs, mdadm, vgcreate, mergerfs,
  snapraid, mkfs.xfs, mkfs.ext4) is listed after the others, dimmed, with what to
  install in GOOD FOR ("needs zfsutils-linux: sudo apt install zfsutils-linux", the
  package and command for this distribution as in `bp doctor`); Enter on it repeats
  that and doesn't go on. The same goes for the common layouts that
  need more disks than picked (ZFS mirror, raidz1, Btrfs raid1, md RAID 5 + LVM,
  mergerfs + SnapRAID: "needs 2+ disks (1 picked)") and, when a picked disk keeps its
  files, every layout but mergerfs + SnapRAID ("would erase the files on sdX; untick
  it, or wipe it first") (hiding them read as "only mergerfs works").
  When nothing fits, the layouts still show, dimmed, and the bottom line names one
  reason. Defaults: name tank/data/disk, mount `/srv/NAME`,
  one volume `data` (LVM: `100%FREE` mounted at `/srv/NAME`), schedules scrub monthly,
  check daily, snapshots daily keeping 7 (ZFS recursive, Btrfs top). Mount points are
  checked against what is mounted, fstab and each other before going on.
- Added the same day:
  - **mergerfs + SnapRAID** layout (2+ disks; 2 parity from 4 disks). Parity goes on
    the largest disk(s), so it is never smaller than a data disk. Each disk is
    formatted XFS and mounted at the next free `/mnt/diskN` / `/mnt/parityN`
    (`bp disk format`), then `bp snapraid init --data ... --parity ...` and
    `bp mergerfs create MOUNT /mnt/disk...`. The array name is the pool mount's last
    part (as `bp ls` names it), default `storage` at `/srv/storage`. No volumes step.
    Schedules: SnapRAID sync nightly 03:00, SnapRAID scrub Sundays 05:00, check daily.
  - **Disks that already have a filesystem** (for mergerfs): a data disk with exactly one
    xfs/ext4/btrfs filesystem (whole disk or its only one on a partition), not the
    system's and in no array, can be ticked and keeps its files. NOTE says
    "xfs at /mnt/x, kept: pool only". Picking one leaves only the mergerfs + SnapRAID
    layouts (all others erase). A kept disk stays where it is mounted, or gets
    `bp disk mount DISK /mnt/diskN`; empty disks are formatted. Parity goes on empty
    disks when they are at least as big as every data disk, else on the largest (the
    name step then says the parity disk needs room next to its files).
  - **Encryption** (a field on the name step, ←→/Space): none; LUKS with a key file
    that unlocks at boot; LUKS with a passphrase-protected key file (unlock with
    `bp luks open` after boot); LUKS with a passphrase only. Key modes make the key
    `bp luks key create NAME [--passphrase]` first unless the store has one by that
    name, then format with `--key NAME`. LUKS goes under each disk for ZFS and Btrfs
    (mappers `NAME-1`, `NAME-2`, ...) and on the md array for md + LVM / md + Btrfs
    (`NAME_crypt`). Not offered for one-disk XFS/ext4 and mergerfs + SnapRAID yet
    (`bp disk format` takes a whole disk, not a mapper).
  - **Schedules step**: suggested rows pre-ticked; columns TASK,
    TARGET, WHEN, KEEP, ID. Ctrl+N adds a row, Space on TASK cycles the tasks this
    array can run, Tab moves between columns, TARGET and KEEP (`24h 7d 4w 6m`) are
    edited on snapshot rows, WHEN on all; Ctrl+D removes a row. Enter checks: WHEN
    set, ids unique (and not in config.json), KEEP parses, a snapshot target inside
    the array (ZFS: the pool or a dataset below it; Btrfs: a path).
  - **Main screen**: a loop where you look at the config as a whole, request
    a change and look at the new config.
    - One table of the whole box, columns ARRAY, DISK (name, size, state), VOLUME
      (name, mount, FS, used), SNAPS (a count), JOBS (a count). Each array is a block
      of rows with heavy borders around it and light ones inside; the array name
      and its kind (`ZFS raidz1`, `md RAID 5 + Btrfs`) show once, in the middle of
      the block's visible rows, so a 14-disk block that scrolls keeps them on
      screen. The array's own top volume comes first (the pool's root dataset, the
      Btrfs top level, the mergerfs pool mount). A disk no array uses that holds
      filesystems is its own block; blank disks and the rest are one `spare` block
      at the end. The title line counts arrays and spare disks; the bottom line sums
      up (`✗ 1 problem · ! 3 warnings` or `all healthy`) and names the keys.
    - A "Details" box under the table for the focused cell: its name and kind on
      the first line, then problems and warnings, then the facts. On an array or one
      of its disks it shows the disk count with states (`12 disks: 11 ok, 1
      faulted`). On a volume: mount, FS, used, the snapshot count, the
      newest and the space they hold, the jobs and when the next runs.
    - Colors: red `✗` = a problem now (array not healthy, a bad
      disk, scrub errors, 95% full, the last run of a job failed); yellow `!` = a
      recommended job missing or overdue (no scrub job for a redundant array, no
      check job, SnapRAID without sync and scrub jobs; a job more than twice its
      interval late; SnapRAID sync older than 7 days) or 85% full. The mark goes on
      the cell (array, disk, JOBS) and the Details box says what is wrong and what
      to do ("Ctrl+N on JOBS adds it", "Enter on the disk: Replace").
    - Keys: arrows (or Tab) move between cells, PageUp/PageDown/Home/End; Enter on
      ARRAY, DISK or VOLUME opens a menu under the cell with only what applies (the
      same actions as before, below); Enter on SNAPS opens the snapshot list of that
      volume, on JOBS its jobs; `j` lists all jobs, `l` what ran; `q` quits.
      **Ctrl+N** makes a new one of what is highlighted: on a spare blank disk a new
      array with that disk ticked, on ARRAY a new array, on VOLUME a new volume in
      that array (mergerfs has one volume, its pool mount, and md holds none: the
      bottom line says so), on SNAPS a snapshot now, on JOBS a new job for that
      array, with the missing recommended ones already in the rows.
    - Snapshot list: SNAPSHOT, TAKEN, SIZE, BY. SIZE is the space only that
      snapshot holds, as of now: ZFS `used` (and the volume's
      `usedbysnapshots` as the total); Btrfs from `btrfs filesystem du -s` on the
      snapshots, measured in the background when the list opens (quotas are not
      turned on for it); `bp snapshot ls btrfs T --sizes` does the same. Enter opens
      roll back / clone / destroy, Ctrl+N takes one, `p` prunes, Esc goes back.
    - Jobs list: in time order, next run first (NEXT, LAST, RESULT, TASK, TARGET,
      WHEN), from the systemd timers. Enter: Run Now, Show Output, Remove Job;
      Ctrl+N adds one; `a` shows all arrays' jobs. A running job (started by its
      timer, Run Now or anyone) shows `running N%` (the last percentage it printed,
      e.g. scrub or snapraid sync) or `running, 3 minutes`, read again in the
      background every 2 s (20 s when nothing runs and the list is closed) through
      `bp --json schedule ls`, without moving the cursor. Run Now is
      `bp schedule run ID --no-wait` (`systemctl start --no-block`), so the job
      outlives bp. When one ends the bottom line says `ID finished: RESULT`. Show
      Output runs `bp schedule log ID` (the last run's journal, followed while it
      runs). The main table's JOBS count shows `▶` while one runs.
    - Colour: one teal accent (truecolor, else cyan; none with
      NO_COLOR) for column headers, window titles and running jobs only; red and
      yellow stay for problems and warnings.
    - What ran (`l`): this session's runs, newest first, with the commands in the
      Details box; Enter opens the full output. After a run the bottom line says
      `✓ WHAT · ▸ N commands (l)`; the commands stay folded unless asked for. A
      failed run opens its output and names the failed command.
    - New cells after a change are marked `●` until the next change, so the new
      state is easy to spot. The new-array and add steps (disks, layout, details,
      volumes, schedules, review) open over the table and come back to it.
    - Menus: the title says what the menu is for ("Array
      Options", "Disk Options", "Volume Options", "Snapshot Options", "Job
      Options", "Spare Disks Options"); entries are just the action ("Run Now",
      "Remove Job", "Wipe", "Roll Back"); only a dimmed option keeps its reason.
      The confirm window that opens after it is titled with the entry ("Wipe")
      and says each thing once: the command (which names the
      item), warnings, what else is lost, then the question; a line the question
      already says ("erases: everything on sdX" beside "Type sdX to erase
      everything on it") is left out, and the keys sit on their own line. Letters are not
      shortcuts. Delete = the remove/destroy/wipe entry and Ctrl+R = run now (a
      job; scrub on an array), in the open menu and on the highlighted item
      itself, always through the usual confirmation; the menu shows "Del" /
      "Ctrl+R" beside those entries only.
    - Actions, each running real bp commands:
      - Array: add a volume or a schedule; scrub; stop a running scrub; add a
        disk (a second menu of the blank free disks: `zfs pool attach`, `mdadm add`,
        `btrfs device add`, `lvm vg extend`, `mergerfs branch add`, `snapraid disk
        add`, or for mergerfs + SnapRAID `snapraid disk add D --mount /mnt/diskN` then
        `mergerfs branch add`); grow to the disks' full size (`zfs pool expand`,
        `btrfs resize`, `mdadm grow --max-size`); export (`zfs pool export`) or stop
        (`mdadm stop`); lock a ZFS pool on LUKS (export, then `luks close` each
        mapper); repair when not healthy; destroy. No array shrink.
      - Volume: set properties of a dataset (typed `PROP=VALUE ...`: `zfs dataset
        set`), mount / unmount a dataset (`zfs dataset mount|unmount`), resize a
        zvol or LV (typed size), mount an unmounted subvolume (typed path: `btrfs
        mount ARRAY PATH --subvol S`), destroy (not the array's own top volume).
        Every other kind (subvolume, LV, filesystem on md or LUKS, mergerfs pool)
        has Unmount / Mount too: `bp volume unmount PATH`
        unmounts it and comments its /etc/fstab line out as `#bp-unmounted ...`
        (stays unmounted over a reboot; busy = the umount fails, fstab untouched,
        never forced or lazy); `bp volume mount PATH` restores that line and
        mounts. Mount asks "Mount at" with the old path filled in (Enter keeps it;
        another path: `bp volume mount OLD --at NEW`). Mounted volumes, ZFS
        datasets too, have Change Mount (`bp volume move OLD NEW`): unmount, point the fstab line (ZFS: the mountpoint property)
        at NEW, make the folder, mount; if the new mount fails the old line comes
        back and it is mounted where it was. Refused before anything changes when
        NEW is a system path, mounted on, in fstab already, or a folder with files,
        and when OLD is a mergerfs branch or named in snapraid.conf. A volume
        keeps one fstab line: live while mounted, commented by
        bp only while unmounted, rewritten (not added to) when the path changes;
        Mount, Change Mount and `bp btrfs mount` drop leftover lines bp commented
        for the same volume (same source and subvol=), never other comments.
        Moving keeps jobs working: a mergerfs pool is named
        from `fsname=mergerfs-NAME` (bp's create sets it), not its path, so its
        name, jobs and history stay; jobs whose target is the old path (a Btrfs
        snapshot target) are pointed at the new one, units rewritten. An unmounted mergerfs pool
        stays listed (found from its fstab line, live or commented), its volume
        "not mounted", with Mount; its branch disks stay its members. Commented
        by bp it is no problem; a live fstab line that isn't mounted is one.
        Destroying it removes the commented line.
        Destroying a mounted volume or array unmounts it first, after the
        confirmation: subvolume delete and md destroy now do,
        as ZFS, LVM and mergerfs already did; a busy mount stops it before
        anything is destroyed.
      - Snapshot: roll back, clone, destroy; the list's keys take and prune. A ZFS
        rollback past newer snapshots is offered (`--destroy-newer`). The window,
        titled "Snapshot Rollback", shows the command and then the questions,
        newest first, `destroy` to each: "Destroy data since NEWEST snapshot?", then
        "Destroy T snapshot?" for each newer one down to the target (never the
        target); no erases lines. Nothing runs until the last answer.
        With nothing newer it asks only "Destroy data since S snapshot?". A Btrfs
        rollback can jump between snapshots, so it asks "Snapshot current data
        before rolling back?" with `Confirm [YES|no]: ` (Enter alone is yes): yes
        saves the current data as `blockplane-btrfs-pre-rollback-TIME` (an ordinary
        snapshot in the list; prune leaves it unless `--label pre-rollback`), then
        rolls back; no asks "Destroy data since BASE snapshot?" with `[destroy|NO]` and
        runs `--discard-current`. The old subvolume is deleted only once the
        rolled-back one is mounted; no hidden pre-rollback copies are kept any more. bp doesn't try to tell whether anything changed since
        the base (Btrfs doesn't say; skip the snapshot if you like).
      - The snapshot list marks with `[base]` the one the live data is based on: ZFS, the newest; Btrfs, from `btrfs subvolume list -a -q
        -u`, the newest snapshot of the live subvolume, else the snapshot it was
        made from (after a rollback); no mark when that one is gone.
      - Disk of an array: take offline / bring online, replace (a second menu of
        blank disks big enough), md mark failed or remove, Btrfs remove, mergerfs
        data disk out of the pool.
      - Spare disk, blank: new array with it, format (a filesystem menu, then a
        mount path), add to an array, zero. A disk that holds something: wipe, zero,
        mount (one unmounted filesystem), plus what matches it: import a ZFS pool,
        start md arrays from mdadm.conf, unlock LUKS volumes. Nothing destructive on
        the system disk.
    - Running an action never leaves the screen (dropping out was
      disorienting). First bp dry-runs each command (`bp --dry-run --json
      --no-input ...`) and a window shows the exact commands and their plans (what
      they erase, notes, the steps). When a plan erases data the window asks to type
      its name (the plan's confirm word), else it asks its question and then
      `Confirm [yes|NO]: ` with the typed text shown: only the
      word yes + Enter goes on, Enter alone or no cancels, anything else clears
      the field and asks again, each question starts empty. A question that
      starts with "Destroy" takes `Confirm [destroy|NO]: ` instead, and only the
      word destroy goes on. The typed name stays only for whole
      disks and arrays; destroying a volume, dataset, subvolume, zvol, LV or
      snapshot asks "Destroy NAME and everything on it?", adding "It also
      destroys 3 snapshots, 1 dataset." when more goes with it. Esc cancels; keys typed
      while bp was checking are dropped. A destroy that holds volumes is checked
      again with `-r`, so the window lists them. When bp refuses, the window shows
      why and nothing runs. Later commands of a chain that depend on the first are
      checked when they run.
    - Then the commands run one by one as `bp --yes --no-input ...` (the window was
      the confirmation), output shown in a window as it comes, stopping at the first
      failure; Enter closes it after they end and the screen is read again. With -n
      they run with -n. Every command, its output and how it ended is appended to
      the log: /var/log/blockplane/configure.log as root, else
      `$XDG_STATE_HOME/blockplane/configure.log` (~/.local/state). Running the new
      array plan from the review works the same way (no --yes: a step that would
      erase data stops it), and a failed run goes back to the review to go on from
      the failed command.
    - Only commands that ask for a passphrase themselves (`luks open`, `luks format`
      without --no-passphrase, `luks key create`) still run on the plain terminal:
      the window says so, bp configure steps aside, and comes back after Enter. The
      log notes them and how they ended (not their output). Nothing destructive is
      offered for the system's arrays, volumes (/, /boot, /usr, /var, /home, swap)
      or the system disk.
    - Shown when the box has arrays, a disk that isn't blank, or something to import
      or unlock; else bp configure starts at the disks step. Esc from the first step
      of a path goes back to the table.
- Not yet: encryption for one-disk and mergerfs + SnapRAID layouts, ext4 for LVs added
  to an existing VG (XFS), replace for LVM and mergerfs/SnapRAID disks.

## 12c. Web UI (later)

After `bp configure` (the TUI is the main friendly interface); kept here mostly for a
Cockpit plugin.

One single-page app (static HTML, JS and CSS, no CDN, no build step required) that
works in two places, with no storage logic of its own: every view is a `bp ... --json`
command and every change is a `bp` command.

- **Views:** overview (`bp ls --json`: volumes, arrays, disks), array and disk details,
  health (`bp check --json`, `bp disk check`), scrubs with live progress, snapshots,
  schedules, and the `bp configure` steps as a form.
- **Changes:** the UI first runs the command with `--dry-run --json` and shows the plan
  (commands, file edits, warnings) and the equivalent `bp` command line; confirming
  runs it for real (typed name for anything that erases, as in the terminal), and
  progress streams from the JSON lines of section 10.
- **Transport:** a thin layer with one call, `run(argv)`, which gives back the JSON
  lines as they come, the exit code, and a way to cancel. Nothing else in the app knows
  where it runs.
  - Cockpit: `cockpit.spawn(["bp", ...argv], {superuser: "require"})` with its stream
    callbacks. Packaged as a Cockpit plugin (`manifest.json` plus the same static
    files, installed under `/usr/share/cockpit/blockplane/`), so Cockpit's login,
    TLS and admin rights are used as they are.
  - Standalone: `bp web` serves the files and one endpoint (`POST /run` with the argv
    as JSON, answered as a stream of JSON lines; closing the request stops the command).
- **`bp web` (standalone server):**
  - Listens only on a Unix socket, never TCP: `$XDG_RUNTIME_DIR/bp.sock`
    (`/run/user/UID/bp.sock`) by default, mode 0600, owned by the admin who starts it.
    The socket's file permissions are the access control, so there is no login and no
    TLS. The admin starts it and reaches it with one SSH command:

    ```console
    $ ssh -L 8080:/run/user/1000/bp.sock box bp web
    bp web: listening on /run/user/1000/bp.sock
    open http://localhost:8080/?token=3f9c...e1 (stops when this ssh session ends)
    ```

    Opening that URL sets the token as a cookie and redirects to `http://localhost:8080/`,
    so the token leaves the address bar and the history. Closing the SSH session stops
    `bp web` (it removes its socket); the next run makes a new token, so an old URL or
    cookie stops working.
  - Runs as that admin; root commands go through `sudo -n`, as the CLI does. At start it
    checks that sudo works without a prompt. If it doesn't, it says so and suggests
    either a sudoers rule for bp or `sudo bp web`, which runs as root and gives the
    socket to the user who ran sudo (`SUDO_UID`).
  - Runs only its own binary, with the argv from the request, never a shell or any
    other program.
  - Protection from other web pages open in the same browser (they can reach
    localhost:8080 too): the random token (32 bytes, new each
    run) printed with the URL. The first request with `?token=` gets it back as a
    cookie (`HttpOnly`, `SameSite=Strict`, `Path=/`) and a redirect to the same path
    without the token; every later request needs the cookie. The server also checks
    that Host is `localhost` or `127.0.0.1` with the port, and that Origin, when sent,
    matches it. Anything else gets 403.
  - Keeps no state: no database, no sessions beyond the token. It stops when the SSH
    session (or terminal) that started it ends, or with Ctrl-C.
  - The static files are built into the binary, so `bp web` still needs nothing
    installed beyond bp.
- **Order:** `bp configure` first; its steps and the
  `--dry-run --json` plans it needs are what the UI would then show as forms.
- Out of scope for the UI: users and roles, more than one host per page, anything that
  isn't storage.

## 13. Implementation

- Rust, stable toolchain, one binary. Release builds for x86_64 and aarch64, static
  (musl). Installable from crates.io (name to check), GitHub releases, and later a
  `.deb`.
- Few crates: `clap` (CLI), `serde` + `serde_json`, `anyhow`/`thiserror`, a small
  progress bar crate, the line wizards of section 12 in bp's own `src/ask.rs`,
  and Ratatui + crossterm for `bp configure` (section 12b). No async runtime.
- bp runs the backends' own tools and reads their machine output where it exists:
  `lsblk -J`, `smartctl -j`, `vgs --reportformat json`, `zpool status -j` (OpenZFS
  2.3+, Debian 13; the `-P` text on older versions), `btrfs --format json device stats`
  (text fallback), and the scripted `-H -p` output of `zpool list`/`zfs list` (a
  tab-separated machine format that every OpenZFS version has, so `-j` adds nothing
  there). md, device mapper (LUKS, LVM) and Btrfs are read from `/sys`, which needs no
  root. `/proc/mounts`, `/etc/fstab` (mergerfs branches) and `snapraid.conf` fill in
  the rest. Text parsing only where there is no other way: `btrfs subvolume list`
  (its JSON is still an experimental build option in btrfs-progs), `df` (no JSON),
  `snapraid status`, and `zpool status` before OpenZFS 2.3. Each JSON reader has a
  test next to its text fallback that both give the same result.
- A detection layer builds one in-memory graph (disks → partitions → md/vdevs →
  filesystems → volumes → mounts). `ls`, `check` and `disk ls` all render that graph.
- Each backend is a Rust module behind one trait (detect, health, scrub, replace).
  Backend-specific commands stay in the module.
- Runs as root; when not root it uses `sudo -n` for changes;
  `--no-sudo` to turn that off. Read-only commands work as a normal user where the
  tools allow it.
- Platform: Linux. Baseline Debian 13 and Ubuntu 24.04+.
- Tests: unit tests on recorded tool output (fixtures per backend and version);
  integration tests in QEMU VMs with real disks for each backend
  (`scripts/vm.sh`).

## 14. Milestones

1. Skeleton: CLI, JSON output, detection graph, `bp ls`, `bp disk ls`, `bp disk info`,
   `bp doctor`; the test VM (`scripts/vm.sh`) and real-storage CI.
2. `bp check` and `bp disk check` for all backends; history file.
3. Backend commands for ZFS and mdadm + Btrfs, with disk safety and persistence.
4. mergerfs + SnapRAID and LVM commands; partitioning, `bp fs`, `bp disk format`, LUKS
   and ZFS encryption.
5. Repair: `bp disk offline/online`, `bp replace`, `bp rebuild`, `bp repair`;
   `bp scrub`, `bp disk burn-in`, `bp snapshot`, `bp bench`.
6. Config file, `bp schedule` (including snapshot schedules with retention).
7. Wizards for the create commands and `replace` (each command's flags come first,
   the wizard is added on top).
8. Later, once commands are stable: schedule hooks and `command` tasks (section 11),
   health events and logging, `bp tui`,
   `bp compare` (it can come earlier: it only needs `ls --json` and `bench --json`).
9. Later: physical slots. `bp disk locate DISK [--off]` blinks the bay LED (`ledctl`,
   or SES enclosures through `/sys/class/enclosure`), and a slot map shows each disk's
   physical bay in `bp ls`, `bp disk ls` and repair output ("sde, bay 3"). The map comes
   from SES where the enclosure has it, otherwise from a small user file mapping bay
   names to by-id paths (`bp disk slot set 3 sde`).
10. Later: `bp disk rescue SRC DST`, a ddrescue wrapper for disks with no redundancy
    behind them (an OS disk, a single-disk volume, a mergerfs branch without parity).
    It keeps a mapfile so it can resume, shows progress, refuses a destination that is
    in use or too small, then fixes up duplicate UUIDs (filesystem, LVM, md) on the
    copy. Redundant arrays use `bp replace` instead.
11. `bp configure`, the Ratatui TUI (section 12b).
12. Later: the web UI: the SPA with its two transports, the Cockpit plugin and `bp web`
    (section 12c).

## 15. Open questions

1. **Generic word**: is "array" right for pool / md array / LVM volume group / Btrfs fs / mergerfs
   pool?
   And `bp check ARRAY` rather than `bp array check ARRAY`?
2. **Config format**: plain JSON (no comments) or JSON with comments allowed?
3. **Remote hosts**: a `--host` flag over SSH, or leave that to Ansible?
4. **FreeBSD**: Linux only, or keep ZFS-only support for FreeBSD?
5. **Snapshots for other stacks**: should bp offer snapshots for ext4/XFS on LVM
   thin volumes later, or keep snapshots to ZFS and Btrfs?
