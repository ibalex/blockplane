# Manual test plan (test VM)

Checks by hand what CI checks on loop devices, on the VM's 13 virtual disks
(`sda`..`sdm`, serials `bpdisk1`..`bpdisk13`; the OS is on `vda`). Run the `vm.sh`
lines on the host and the `bp` lines inside the VM (`scripts/vm.sh test ssh`).
bp uses `sudo -n` by itself when it isn't root (the VM user may), so no `sudo` in
front of `bp`. `reset` rolls the VM back to the clean snapshot, which also removes bp, so every
section starts with reset + install.

If the disk names differ, `bp disk` shows which `sdX` is which `bpdiskN`.

## 0. Setup

```console
scripts/vm.sh test reset && scripts/vm.sh test install
scripts/vm.sh test ssh
```

## 1. Read-only views

| Run | Expect |
|---|---|
| `bp --version`, `bp --help` | version; commands grouped under Inspect, Maintain, Configure |
| `bp zfs`, `bp mdadm`, `bp btrfs`, `bp luks`, `bp snapraid` | the backend's list (`bp zfs`: POOLS, DATASETS), then `Commands:` with one line per noun and its verbs |
| `bp map` | unknown command (dropped) |
| `bp doctor` | every tool found (the VM installs them all) |
| `bp disk` | 13 disks, model `TESTDISK`, serial `bpdiskN`, all `free` |
| `bp disk -l`, `bp disk -f` | WWN/firmware/by-id columns; only free disks |
| `bp disk info sda` | identity, by-id, SMART "unavailable" or a QEMU verdict |
| `bp ls` | the disk list, every disk `free` (no volume or array tables yet) |
| `bp ls` with arrays (any time later) | three tables under VOLUMES, ARRAYS, DISKS headings, two blank lines between, rules between arrays (and between every array row) |
| `bp check; echo $?` | INFO lines only (QEMU disks have little SMART), exit 0 |
| `bp check` with a disk in no array | that disk is listed as `sdX (unused)` |
| `bp check sdX` | only that disk's SMART findings |

## 2. ZFS

```console
bp -n zfs pool create tank mirror sda sdb   # preview: commands, "erases", nothing changes
bp zfs pool create tank mirror sda sdb # asks you to type: tank
```
Expect: the tree for `tank` (mirror, sda + sdb with model/serial). Then:

| Run | Expect in `bp ls --tree` |
|---|---|
| `bp zfs pool create tank mirror sda sdb` again | "nothing to do, already as asked", exit 0 |
| `bp zfs pool create t2 sda` | refused: sda is in use (zfs tank) |
| `bp -y zfs pool add tank spare sdc` | `spares` branch with sdc |
| `bp -y zfs pool add tank mirror sdd sde` | 2 x mirror, 4 disks |
| `bp -y zfs pool add tank sdf` (also with `--force`) | refused: a single disk on a mirror pool; points to `bp zfs pool attach` |
| `bp zfs pool attach tank` (pick vdev, then disk) | asks which mirror, then a free disk; prints the equivalent command; that mirror now has 3 disks |
| `bp zfs pool attach tank mirror-0 sdb` with a smaller disk | refused: must be at least as big |
| On a raidz pool: `bp -n zfs pool attach POOL sdX` | OpenZFS 2.3+: plan shows `zpool attach POOL raidz1-0 ...` and the note about old data; older ZFS: refused, names 2.3 |
| `bp zfs dataset create tank/media -o recordsize=1M` | `tank/media` under volumes |
| `bp zfs dataset set tank/media compression=zstd`, `bp zfs dataset get tank/media compression` | value zstd, source local |
| `bp zfs volume create tank/vm --size 1G --sparse --block-size 16K` | `/dev/zvol/tank/vm` exists; `bp zfs volume ls` shows THIN yes, BLOCK 16K |
| `bp zfs` | POOLS, DATASETS (filesystems only), VOLUMES sections, then Commands with a `bp zfs volume` line |
| `bp zfs volume resize tank/vm 2G`; `bp zfs volume resize tank/vm 1G` | grown (note about rescanning in the guest); shrink refused without `--shrink` |
| `bp snapshot create zfs tank/vm`, then `bp zfs volume clone` (pick) | clone made, note `/dev/zvol/tank/vm-clone-...`; no canmount/share errors |
| `bp zfs dataset destroy tank/vm` | refused: it's a volume, use `bp zfs volume destroy` |
| `bp zfs dataset ls` | tank, tank/media, tank/vm |
| `bp zfs pool ls`, `bp zfs pool ls tank` | one line: size, used, free, cap, frag, health, layout |
| `bp zfs ls` | `pools` section, then `datasets` section |
| `bp zfs pool status tank` | full `zpool status -v` output |
| `bp snapshot create zfs tank/media`, then `bp zfs dataset clone tank/media@blockplane-zfs-manual-... tank/media-old` | tank/media-old exists but is NOT mounted or shared (canmount=noauto, sharenfs/sharesmb off); again = nothing to do. With `--mount` it is mounted |
| `bp zfs dataset promote tank/media-old` | preview says which snapshots move; `zfs get origin tank/media` now points at tank/media-old |
| `bp zfs dataset promote tank/media` | swaps back; once more = "not a clone" |
| `bp snapshot clone zfs tank/media@blockplane-zfs-manual-...` | `tank/media-clone-manual-...` exists, not mounted, not shared |
| `bp snapshot clone zfs tank/media@blockplane-zfs-manual-... old --mount /srv/old` (Btrfs: `btrfs /srv/data@...`) | writable copy at /srv/old; original unchanged |
| `bp snapshot ls -a`; `bp snapshot ls` and pick the last entry (all; targets numbered as in `bp snapshot create`) | every snapshot of every ZFS dataset and Btrfs subvolume, hand-made ones marked other |
| `bp mdadm destroy`, `bp zfs pool destroy`, `bp btrfs subvolume delete` (nothing else) | numbered list of arrays/pools/filesystems, then (subvolume) of subvolumes; prints the full command, then the usual preview and "type NAME" |
| `bp zfs pool create` / `bp mdadm create` / `bp btrfs create` (nothing else) | asks name (Enter = tank/data), layout or level, then free disks as `1 2`; prints the full command |
| `bp --no-input mdadm destroy; echo $?` | prints the md arrays, "no array given", exit 1 (never waits) |
| `bp snapshot clone` (nothing else) | pick target, then snapshot; asks name (Enter = default), mount (y/N, path), ZFS sharing (y/N); prints the equivalent command and the plan, then `Clone now? [Y/n]` |
| `bp snapshot rollback zfs tank/media@<older one>` with newer snapshots | refused; lists the newer snapshots and suggests clone or a backup |
| `sudo zpool scrub -w tank; bp check tank; echo $?` | OK tank, exit 0 (before the scrub: warning "never scrubbed", exit 1) |
| `bp zfs pool export tank` | tank gone; "not active: zfs pool tank, not imported: sda, sdb, ..." |
| `bp zfs pool import tank` | tank back with everything |
| `bp -y zfs dataset destroy tank/media` | tank/media gone |
| `bp -y zfs pool destroy tank` (datasets still on it) | refused: lists the datasets, says add `--recursive`, points to `bp zfs dataset destroy` |
| `bp zfs pool destroy tank` (type `tank`) | preview lists "N datasets holding X" and each dataset with its size, a note pointing to `bp zfs dataset destroy`; one `tank` confirms all; tank gone; sda..sde listed as plain free disks, no labels |

Other layouts (destroy between them): `raidz1 sda sdb sdc`, `raidz2 sda sdb sdc sdd`,
`raidz3 sda sdb sdc sdd sde`, `mirror sda sdb mirror sdc sdd`, and a plain stripe
`sda sdb` (warns: no redundancy). `bp zfs pool create --help` lists them.

## 3. mdadm (+ Btrfs on top)

```console
scripts/vm.sh test reset && scripts/vm.sh test install
```

| Run | Expect |
|---|---|
| `bp -y mdadm create data --level 5 sda sdb sdc` | tree: raid5, 3 disks (resync shown as a problem until done) |
| `grep data /etc/mdadm/mdadm.conf` | an `ARRAY /dev/md/data ...` line |
| `bp -y mdadm add data sdd` | sdd listed as `spare` |
| `bp mdadm fail data sdb` | sdb `faulty`, sdd rebuilding; `bp check` CRITICAL, exit 2 |
| `bp mdadm remove data sda` | refused: active member, fail it first |
| `bp mdadm remove data sdb` | sdb gone from the array and back as a free disk |
| `bp ls --table` | DISKS column shows the members |
| `bp -y btrfs create data -L data --mount /srv/data` | tree `data  mdadm → btrfs`, mounted at /srv/data; fstab line by UUID |
| `bp btrfs subvolume create data @media --mount /srv/media` | `@media  /srv/media` under volumes |
| `sudo umount /srv/media; bp ls data --tree` | `@media  (not mounted)` |
| `bp -y btrfs subvolume delete data @media` | gone, and its fstab line too |
| `bp btrfs destroy` (pick the filesystem) | preview: umount each mount (deepest first), fstab lines by UUID, `wipefs -a` per device; type the label; then gone from `bp ls`, devices free (on md: array stays, hint to `bp mdadm destroy`) |
| `bp mdadm destroy data` | refused while /srv/data is mounted |
| `bp mdadm remove data` (no failed or spare member) | after picking the array: "has no failed or spare members", suggests `bp mdadm fail data DEVICE` |
| `bp mdadm` / `bp mdadm ls` | ARRAYS and VOLUMES tables like `bp ls` (the tree is `bp ls --tree data`) |
| `sudo umount /srv/data; bp -y mdadm destroy data` | refused: subvolumes on it, add `--recursive` |
| `bp mdadm destroy data` (type `data`) | preview lists the subvolumes on it; array gone, disks free, mdadm.conf and fstab lines removed |
| `sudo reboot`, then `bp ls` | nothing comes back, boot doesn't hang |

## 4. Btrfs on disks

```console
scripts/vm.sh test reset && scripts/vm.sh test install
```

| Run | Expect |
|---|---|
| `bp -y btrfs create sda sdb -L pool --mount /srv/pool` | raid1, 2 disks, mounted |
| `bp -y btrfs device add pool sdc` | 3 disks, with a hint to balance |
| `bp btrfs balance pool --data raid1c3 --metadata raid1c3` | layout `data raid1c3, metadata raid1c3, 3 disks` |
| `bp btrfs device remove pool sdc` | refused or fails: raid1c3 needs 3 disks (convert back first) |
| `sudo reboot`, then `bp ls` | pool mounted again from fstab |

## 5. Disk tests

| Run | Expect |
|---|---|
| `bp disk check sda` | progress, then a result (or "SMART unavailable", exit 3, if QEMU's disk has no self-test) |
| `bp disk check sda --no-wait`, then `--status`, `--abort` | started / progress / aborted |
| `bp disk burn-in sdf` (a free disk) | asks to type `sdf`; SMART short test %, then `badblocks pattern 1/4 write N%` ... read, then the long test; at the end `sdf: passed` (QEMU disks without SMART: badblocks only, note) |
| `bp disk burn-in sdf sdg --quick` | two lines updating side by side; no long test |
| `bp disk burn-in sda` (in an array or the OS disk) | refused, exit 3 |
| `bp -n disk burn-in sdf` | the smartctl/badblocks commands, nothing runs |
| `bp bench /srv/tank` | "4 tests x 30 s on a NG test file on xfs"; table TEST / IOPS / MB/s / LAT p50 / LAT p99; no `.bp-bench.tmp` left |
| `bp bench tank --quick` (a ZFS pool) | uses its mount point; note about no direct I/O on ZFS |
| `bp bench /srv/tank --quick --compare` (a second time) | a CHANGE column with % per test |
| `bp bench` | a list of mounted volumes and disks to pick from |
| `bp bench sdf` (free disk) | asks to type sdf (write tests erase it) |
| `bp bench sda --tests randread,read` (disk in use) | runs read only; `bp bench sda` refuses (in use) |
| `bp bench /srv/tank --fio-args '--numjobs=4' -o fio.json` | runs; fio.json has fio's full output |
| `bp bench --fio-job my.fio` | one row per job of the file |

## 6. Scripting

| Run | Expect |
|---|---|
| `bp ls --json \| jq '.arrays[].name'` | array names |
| `bp zfs pool create x mirror sda sdb` with no terminal (`< /dev/null`) | refused: needs --yes |
| `bp -n --json zfs pool create x mirror sda sdb \| jq .plan.steps` | the plan as data |
| `bp check --json \| jq .check.exit` | same number as the exit code |

## 7. Snapshots and schedules

```console
scripts/vm.sh test reset && scripts/vm.sh test install
bp -y zfs pool create tank mirror sda sdb && bp zfs dataset create tank/media
bp -y btrfs create sdc sdd -L pool --mount /srv/pool
bp btrfs subvolume create pool @data --mount /srv/data
```

| Run | Expect |
|---|---|
| `bp snapshot create zfs tank/media`, `bp snapshot create btrfs /srv/data`; `bp snapshot create tank/media` (no backend) is a usage error | `blockplane-zfs-manual-<time>` and `blockplane-btrfs-manual-<time>` snapshots |
| `bp disk ls` | STATE, ARRAY, ROLE, NOTE columns; ARRAY names match `bp array ls` |
| `bp array ls`, `bp array ls tank --json` | one line per array with SIZE / USED / FREE / USE% / DISKS |
| `bp volume ls`, `bp volume ls tank` | datasets, zvols, subvolumes, LVs, mergerfs with ARRAY; SIZE only on LVs and zvols; FREE elsewhere = the array's FREE in `bp array ls` |
| `bp disk format sdX --fs ext4` (no mount), then `bp volume ls` | `/dev/sdX1` listed last with ARRAY `-`, FS ext4, MOUNT `-`; a LUKS partition shows `luks (locked)` or `luks, xfs`; the disk's NOTE stays empty |
| `bp snapshot` (and `bp snapshot targets --json`) | lists `zfs tank/media`, `btrfs /srv/data`, ... |
| `bp snapshot create`, type a number | snapshot of that target; the full command is printed first |
| `bp snapshot rollback`, pick a target, then a snapshot (newest first) | asks to confirm as usual; full command printed |
| `bp snapshot create < /dev/null` | prints the targets, exits 1, doesn't wait |
| `bp snapshot ls zfs`, `bp snapshot ls btrfs` | each lists its own, BY `bp`; `bp snapshot ls` alone is a usage error |
| `echo a \| sudo tee /srv/data/f`, `bp snapshot create btrfs /srv/data --label t`, `echo b \| sudo tee /srv/data/f` | |
| `bp snapshot rollback btrfs /srv/data@blockplane-btrfs-t-...` (name from `ls`) | no typed name (nothing is lost); then `cat /srv/data/f` says `a`, `bp snapshot ls btrfs /srv/data` lists both plus `blockplane-btrfs-pre-rollback-...` holding the data from before; no `@data.pre-rollback-...` subvolume is left |
| The same with `--discard-current` | asks you to type `/srv/data`; no pre-rollback snapshot is made |
| `sudo zfs snapshot tank/media@mine`, `bp snapshot rollback zfs tank/media@blockplane-zfs-manual-...` | refused: a newer snapshot exists (`--destroy-newer`) |
| `bp snapshot prune zfs tank/media --keep-daily 1` | deletes nothing: manual and hand-made snapshots are never pruned |
| `bp snapshot destroy zfs tank/media@mine` | asks `yes`, then gone |
| Put the config below in `/etc/blockplane/config.json`, then `bp schedule ls` | `not applied`, hint to run apply |
| `bp -n schedule apply`, then `bp schedule apply` | shows the unit files, then writes them; `systemctl list-timers 'blockplane-*'` lists both |
| `bp schedule run snap-media`, then `bp snapshot ls zfs tank/media` | a `blockplane-zfs-snap-media-...` snapshot; `journalctl -u blockplane-snap-media` has the output |
| `bp schedule ls` | `installed`, NEXT in under an hour, RESULT `success` |
| Remove `health` from the config, `bp schedule apply` | its timer is disabled and its files removed |
| `bp schedule add` (no arguments): pick `scrub`, then `tank`, then the suggested time, Enter for the id | prints `bp schedule add --task scrub --target tank --when '*-*-01 02:00' scrub-tank`, writes the config and the timer; `bp schedule ls` shows `scrub-tank` `installed` |
| `bp schedule add`: pick `snapshot`, pick `zfs tank/media`, `hourly`, keep `24 14 8 12` | config entry with `keep`; `systemctl cat blockplane-snapshot-tank-media.service` shows create + prune |
| `bp -n schedule add chk --task check --when daily` | shows the config write and the unit files; nothing changes |
| `bp schedule add chk --task check --when 'every tuesday'` | refused: not a systemd calendar expression |
| `bp schedule add scrub-tank --task scrub --when daily` | refused: the id exists |
| `bp schedule run scrub-tank`, then `bp scrub` | the scrub runs in the service (`journalctl -u blockplane-scrub-tank`), LAST updates |
| `bp schedule rm` (pick `scrub-tank`) | config entry gone, timer disabled and its files removed |
| `bp schedule add --task check --when hourly --no-input` | id `check-all`, target all |

```json
{ "version": 1, "schedules": [
  { "id": "snap-media", "task": "snapshot", "backend": "zfs", "target": "tank/media", "when": "hourly",
    "keep": { "hourly": 24, "daily": 7 } },
  { "id": "health", "task": "check", "when": "*:0/15" } ] }
```

## LUKS

| Run | Expect |
|---|---|
| `bp luks format sdj` (type the passphrase twice) | preview, type `sdj`; then cryptsetup asks the passphrase; `/dev/mapper/sdj_crypt` open; crypttab line `sdj_crypt UUID=... none luks,noauto,nofail` (reboot: no prompt, stays locked) |
| `bp --no-input luks format sdk; echo $?` | refused: needs `--key-file` or a terminal, exit 1 |
| `head -c 64 /dev/urandom > /root/k; chmod 600 /root/k; bp luks format sdk --key-file /root/k` | opened without asking; crypttab line with `/root/k` |
| `bp luks ls` | both volumes: open, crypttab name, key (passphrase / /root/k), 1 slot, aes-xts-plain64 |
| `bp luks key remove sdk_crypt --key-file /root/k` | refused: only one key (and it's crypttab's) |
| `bp luks key add sdj_crypt` | asks an existing passphrase, then the new one twice; `ls` shows 2 slots |
| `bp luks close` (pick) / `bp luks open sdj_crypt` | locked / asks the passphrase, open again |
| `bp btrfs create /dev/mapper/sdk_crypt -L enc --mount /srv/enc`, then `bp luks close sdk_crypt` | refused: in use (mounted) |
| `bp luks header backup sdj_crypt` | asks the file (Enter = /root/luks-header-sdj_crypt.img), 0600 |
| `bp luks key create media` | `/etc/blockplane/keys/media.key`, 64 bytes, mode 400 |
| `bp luks key create vault --passphrase` | openssl asks a passphrase twice; `vault.key.enc`; nothing left in /run/blockplane |
| `bp luks key ls` | media: unlocks at boot; vault: waits for bp luks open |
| `bp luks format sdl --key media` | after `sdl`, cryptsetup asks a backup passphrase twice; crypttab `... /etc/blockplane/keys/media.key luks,nofail`; `bp luks ls` shows 2 slots |
| `bp luks format sdm --key vault`, then `bp btrfs create /dev/mapper/sdm_crypt -L vault --mount /srv/vault` | asks vault's passphrase, then a backup passphrase; crypttab `... vault.key.enc luks,noauto,nofail`; fstab line for /srv/vault has `noauto,nofail` |
| reboot | no prompt, boot goes on; sdl_crypt open; sdm_crypt and sdj_crypt locked, /srv/vault not mounted |
| `bp luks open --all` | asks vault's passphrase once (sdj's own passphrase too), opens both, mounts /srv/vault |
| `bp luks destroy sdj_crypt` | type `sdj_crypt`; closed, erased, crypttab line gone, disk free in `bp disk ls` |

## SnapRAID (bp snapraid)

Start from `vm.sh test reset`, then format three free disks XFS and mount them at /mnt/disk1, /mnt/disk2, /mnt/parity1 (fstab by UUID).

| Run | Expect |
|---|---|
| `bp snapraid init` (pick data 1 2, then parity) | prints `bp snapraid init --data /mnt/disk1 /mnt/disk2 --parity /mnt/parity1`; writes /etc/snapraid.conf |
| `bp snapraid init --data /srv --parity /mnt/parity1` | refused: /srv is not a mount point |
| `bp snapraid sync` | SnapRAID's own progress shown; then "nothing to do" when run again |
| delete 60 files on /mnt/disk1, `bp snapraid sync` | refused: 60 deleted (limit 50); `--force` syncs |
| `bp snapraid scrub -p 100 -o 0`, `bp snapraid fix -e`, `bp snapraid status` | all ok |
| `sudo umount /mnt/disk2; bp snapraid fix -e` | refused: data d2 not mounted, needs a rebuild |
| `bp snapraid fix` | asks to type `fix` (files go back to the last sync) |
| `bp snapraid disk add /mnt/disk3` | `data d3 /mnt/disk3/` appended |
| schedule `{"id":"sr","task":"snapraid-scrub","when":"Sun 05:00","percent":8,"fix":true}`, `bp schedule apply`, `bp schedule run sr` | journal shows sync, scrub, fix -e |
| `bp snapraid destroy` | type `snapraid`; conf, parity and content files gone; files on the data disks stay |

## mergerfs (bp mergerfs)

Needs two or three mounted data disks, for example from `vm.sh test populate`, or
format them by hand: `sudo mkfs.xfs /dev/sdk; sudo mkdir -p /mnt/m1; sudo mount /dev/sdk /mnt/m1` (same for sdl at /mnt/m2).

| Run | Expect |
|---|---|
| `bp mergerfs` | POOLS and BRANCHES tables (the populate pool, if any), then `Commands:` |
| `bp mergerfs create` | asks the mount point, then picks branches from mounted disks; prints the full command, then the plan |
| `bp mergerfs create /mnt/pool /mnt/m1` | warning about one disk; mounted at /mnt/pool, fstab line with `category.create=mfs` |
| `bp mergerfs create /mnt/pool /mnt/m1` again | nothing to do |
| `bp mergerfs branch add pool /mnt/m2` | fstab line now `/mnt/m1:/mnt/m2`, `bp mergerfs ls` shows two branches, pool stayed mounted |
| `bp mergerfs branch remove pool /mnt/m1` | warning that m1's files leave the pool view; files still on /mnt/m1 |
| `bp mergerfs branch remove pool /mnt/m2` | refused: only branch, use destroy |
| `bp mergerfs destroy pool` | lists the pool (unmounted, fstab line removed), note that files stay on the branches; asks to type the pool name; `bp -y` skips the question |

## Disk wipe (bp disk wipe)

| Run | Expect |
|---|---|
| `sudo sfdisk /dev/sdl` (one partition), `sudo mkfs.ext4 /dev/sdl1`, then `bp mdadm create` | sdl not in the numbered list; under "not selectable": `sdl  has partitions: sdl1 ext4 (free it with: bp disk wipe sdl)` |
| `sudo mount /dev/sdl1 /mnt/x; bp -y disk wipe sdl` | refused: mounted at /mnt/x, add --unmount |
| `bp disk wipe sdl` (type `sdl`) | preview lists "the mount at /mnt/x (unmounted, its fstab line removed)"; unmounted, fstab line gone (if any), `wipefs -a` on sdl1 then sdl; `bp disk ls` shows sdl free; `bp disk wipe sdl` again: nothing to do |
| `bp disk wipe vda` (the OS disk) | refused: the system's disk |
| `bp disk wipe sda` (in tank) | refused: part of zfs tank |
| `bp -n disk wipe sdl --zero` | preview ends with `dd if=/dev/zero ... status=progress` |
| `bp disk ls`, `bp volume ls` | ARRAY is the first column |

## Replace disks and grow arrays

Use spare test disks; the sizes matter, so have at least one bigger than the others.

| Run | Expect |
|---|---|
| `bp zfs pool replace tank sdb sdf` (sdf smaller) | refused: must be at least as big |
| `bp zfs pool replace tank` (pick disk, pick new) | plan `zpool replace`, resilver note; after `zpool status` shows it done, sdb is gone from the pool |
| `bp zfs pool expand tank` before every disk of the vdev is bigger | nothing to do, note that the smallest disk sets the size |
| `bp zfs pool expand tank` after both mirror disks are bigger | `zpool online -e` per disk; `bp zfs pool ls` shows the new size |
| `bp mdadm replace data sdc sdg` (sdc working) | `--add` + `--replace --with`; when done sdc is faulty; `bp mdadm remove data sdc` |
| `bp mdadm fail data sdd`, then `bp mdadm replace data sdd sdh` | sdd removed, sdh added, rebuild |
| `bp mdadm grow data --max-size` with a filesystem mounted on it | `mdadm --grow --size=max`, then `xfs_growfs`/`resize2fs`; `df` shows more |
| `bp mdadm grow data --raid-devices 4` with no spare | refused: add a disk first |
| `bp mdadm add data sdi; bp mdadm grow data --level 6` on a raid5 | reshape to raid6 on one more disk |
| `bp mdadm grow data --filesystem` after a reshape | grows what is on it, or nothing to do |
| `bp btrfs device replace data sdc sdj` (sdj bigger) | `btrfs replace start -r`; note pointing to `bp btrfs resize data` |
| `bp btrfs resize data` | `btrfs filesystem resize N:max` for the bigger device; again: nothing to do |

## Generic repair (bp repair, replace, disk offline/online, rebuild)

Use spare test disks (at least one blank one as big as the members).

| Run | Expect |
|---|---|
| `bp repair tank` on a healthy pool | the pool, its check lines, "Nothing to repair." exit 0 |
| `bp disk offline tank sdb`, then `bp repair tank` | step 1 "bring sdb back online"; asks `Step 1: ...? [Y/n]`; Enter runs `zpool online`, then follows the resilver |
| Pull a disk (VM: `virsh detach-disk`), `bp repair tank` | "replace sdX (unavail) with sdY (SIZE, HDD, SMART passed)"; two blank disks: asks which; then `zpool replace` (type the new disk), follows the resilver, then `zpool clear` |
| `bp repair tank` while it resilvers | "A resilver (N%) is running; let it finish" |
| `bp repair tank </dev/null` | steps listed, exit 1 "add --yes ..."; `bp repair tank --yes` runs them |
| `bp repair tank -n` | the diagnosis and each step's plan; nothing changes |
| `bp --json repair tank \| jq .steps` | the steps with candidates |
| md: `bp mdadm fail data sdc`, `bp repair data` | replace sdc (faulty) with a blank disk; rebuild followed |
| md: `bp disk offline data sdc`, `bp repair data` | "bring sdc back online" (its label is still on it) |
| Btrfs raid1: detach a disk, mount `-o degraded`, `bp repair backup` | "replace the missing device with ..."; `btrfs replace start DEVID` |
| mergerfs + SnapRAID: `umount /mnt/disk2`, `bp repair storage` | "replace /mnt/disk2 (not mounted) with ..."; note to just mount it if the disk is fine |
| `bp replace storage /mnt/disk2 sdX` | format sdX at /mnt/disk2 (fstab by UUID), `snapraid -d d2 fix`, `snapraid -d d2 -a check`; files are back; then `bp snapraid sync` |
| LVM VG on two plain disks: `bp replace vg sdb sdc` | `vgextend`, `pvmove` (progress), `vgreduce`; sdb is no longer a PV |
| `bp rebuild` | one line per array (resilver/recovery state or the last one) |
| `bp rebuild data --follow` during a rebuild | progress every 5% (a live line at a terminal); exit 0 at the end |
| `bp disk offline backup sdb` (Btrfs) | refused: points to `bp btrfs device remove` |

## Bare disks: format, mount, add

| Run | Expect |
|---|---|
| `bp disk format` (pick a disk) | asks filesystem (Enter = xfs) and mount point (default next free /mnt/diskN, `-` = no mount), prints the equivalent command |
| `bp disk format sdk --type ext4 --mount /mnt/disk4` | `--type` works the same as `--fs` |
| `bp disk format sdk --mount /mnt/disk4` | asks to type `sdk`; GPT, one partition, XFS, fstab `UUID=... /mnt/disk4 xfs defaults,nofail 0 2`, mounted |
| `bp disk format sdk` again while mounted | refused: in use |
| `bp mergerfs branch add /srv/pool` (pick a disk marked "bare") | asks where to mount (default next free /mnt/diskN), formats after the typed name, then adds the branch live |
| `bp snapraid disk add sdl --fs ext4` | ext4 with no reserved blocks (`tune2fs -l`), added as the next dN |
| `bp snapraid disk add sdm --parity --fs ext4` on a disk over 16 TiB | refused before formatting |

## LVM

| Run | Expect |
|---|---|
| `bp lvm vg create vg0 md0` | PV + VG on the md array, no warning |
| `bp lvm vg create vg1 sdf` | warning: no redundancy, suggests an md array; asks to type vg1 |
| `bp lvm lv create` (pick VG, type name) | asks size (Enter = 100%FREE), filesystem (Enter = xfs, `-` none), mount point; prints the equivalent command |
| `bp lvm lv create vg0 data --size 10G --mount /srv/data` | XFS, fstab line by UUID (nofail), mounted |
| `bp lvm lv resize vg0/data 20G`, then `max` | LV and XFS grow (`df`); `max` again: nothing to do when the VG is full |
| `bp lvm lv resize vg0/data 5G` (XFS) | refused: XFS can only grow, no `--shrink` hint |
| `bp lvm lv resize` (pick an ext4 LV, give a smaller size) | prompt shows its size; plan unmounts, shrinks (`lvreduce -r`), mounts again; type the LV name |
| `bp lvm vg extend vg1 sdg`, `bp lvm pvmove sdf`, `bp lvm vg reduce vg1 sdf` | data moves with progress; sdf free again |
| `bp lvm lv create vg0 pool --size 50G --thin-pool`, `bp lvm lv create vg0 vm1 --size 100G --thin pool` | thin LV larger than the pool, note about DATA% |
| `bp lvm lv remove vg0/pool` | lists pool + thin LVs; `-y` alone refused without `-r` |
| `bp lvm vg destroy vg0` | lists LVs and mounts, type vg0; disks free afterwards |
| `bp lvm`, `bp lvm lv ls`, `bp lvm pv ls` | tables; bare `bp lvm` ends with its Commands lines |

## Scrub

| Do | Expect |
|---|---|
| `bp scrub` | every array with SCRUB (idle) and LAST; LVM and plain mergerfs say "nothing to scrub" |
| `bp scrub tank --follow` | progress line, then "scrub finished, no errors"; exit 0 |
| `bp scrub data` (md), then `bp scrub` | started message; the list shows "scrubbing N%"; `cat /proc/mdstat` shows check |
| `bp scrub data --stop` | md back to idle; the list's LAST ignores the stopped run |
| `bp scrub --all --follow` | all scrubbable arrays start at once, then one result line each as they finish |
| `bp check` after scrubbing md / Btrfs | no "no scrub recorded" INFO for them |
| `bp scrub vg0` | refused: LVM has no checksums or parity, scrub the md array under it |
| config `{"id":"scrub-all","task":"scrub","when":"monthly"}`, `bp schedule apply`, `bp schedule run scrub-all` | service runs `bp scrub --all --follow`; result in `journalctl -u blockplane-scrub-all` |

## Config export

| Do | Expect |
|---|---|
| `bp config export \| less` | one JSON document: arrays, standalone_volumes, disks, zfs, snapshots, scrubs, luks, config, files, notes |
| `bp config export -o /root/box.json`, then `jq '.snapshots \| length' /root/box.json` | "wrote /root/box.json"; the count matches `bp snapshot ls -a` |
| `jq '.zfs.dataset_properties' /root/box.json` | only properties you set (compression, mountpoint, ...), not defaults |
| `jq '.luks' /root/box.json`, `grep -c BEGIN /root/box.json` | key names and paths only; no key contents |
| `bp config export --no-snapshots \| jq .snapshots` | `null` |
| Make a change (`bp zfs dataset create tank/new`), export again, `diff` the two files | the new dataset shows up; little else changes besides `time` |
| `bp config script /root/box.json` on the same box | every command starts with `# already on this box:`; blocks per array under `# ==== ... ====` |
| `bp -y zfs pool create imp mirror sdf sdg`, `bp zfs dataset create imp/docs -o compression=zstd`, `bp schedule add snap-docs --task snapshot --backend zfs --target imp/docs`, export to /root/imp.json, `bp schedule rm snap-docs`, `bp -y zfs pool destroy imp -r` | |
| `bp config script /root/imp.json -o /root/rebuild.sh`, `less /root/rebuild.sh` | block "ZFS pool imp (mirror ...)" with the pool create (by-id disks), the dataset with `-o compression=zstd`, and `bp schedule add snap-docs ...` |
| `sh /root/rebuild.sh` | each create asks before erasing; then the pool, dataset and schedule are back (`zfs get compression imp/docs` = zstd, `bp schedule ls`) |
| `bp config script /root/imp.json` again | only comments, nothing left to run |
| Edit a by-id in imp.json to a made-up name, make the script | `# note: ... isn't on this box` above that create |
| An export with a LUKS VG or mergerfs pool | that block is commented out with a note; the rest is there |


## bp configure (full-screen guided setup)

On the test VM with free disks (`scripts/vm.sh test ssh`, terminal at least 80x24).

| Do | Expect |
|---|---|
| `bp configure` in a window smaller than 80x24 | "needs at least 80x24" message; q quits |
| `bp configure` | step 1 of 6: Disks; free disks first with `[ ]`; disks in arrays or with a filesystem listed below without a box, NOTE says why |
| Move to a disk that holds something, press Space | message "sdX holds ...; free it with: bp disk wipe sdX"; not ticked |
| Tick 3 free disks (Space), Enter | step 2: layouts that fit 3 disks (ZFS mirror, raidz1, Btrfs raid1, md RAID 1/5 + LVM / + Btrfs), each with USABLE and CAN FAIL; no raidz2 |
| Same, on a VM without one backend (e.g. `sudo apt remove mergerfs`, or no ZFS) | its layouts at the bottom, dimmed, GOOD FOR "needs mergerfs: sudo apt install mergerfs"; Enter on one shows that message and stays; `bp doctor` now also lists mkfs.xfs/mkfs.ext4 |
| Pick ZFS raidz1 | step 3: Name `tank`, Mount point `/srv/tank`; typing in Name changes the mount too |
| Set the mount point to one that's mounted (e.g. `/boot`) and press Enter | stays on the step: "already in use on this box" |
| Enter with good values | step 4: one dataset `data`; Ctrl+N adds a row, Ctrl+D deletes, Tab moves to MOUNT |
| Enter | step 5: scrub monthly, check daily, snapshots daily (keep 7) all ticked; Space turns one off, Tab edits WHEN |
| Enter | step 6: the plan as `# ==== ZFS raidz1 tank (3 disks) ====` and the bp commands |
| Esc on any step | goes back one step with the values kept; Esc on step 1 quits ("nothing changed") |
| `s` on the review, Enter | "wrote bp-configure-tank.sh"; the file has the same commands |
| `bp configure` again, same choices, Enter on the review | the commands run in a window inside the screen, output as it comes; Enter after "done" goes to the start screen, which now lists the pool; `bp ls` shows the pool, dataset and `bp schedule ls` the three timers; the log has every command and its output |
| Repeat with md RAID 5 + LVM, filesystem ext4 (←→ on step 3) | step 4 has a SIZE column (`100%FREE`); the plan has `mdadm create`, `lvm vg create data /dev/md/data`, `lvm lv create ... --fs ext4 --mount /srv/data`; no snapshot schedule |
| A command fails during the run (e.g. pick a mount path, then mount something there in another shell first) | the window says "stopped: command N of M failed"; Enter returns to the review, which says how many already ran; running again goes on from the failed one |
| `bp -n configure` or `bp configure -o plan.sh` | review says dry run; Enter doesn't run, `s` saves |
| `bp configure </dev/null` | exit 1, "needs a terminal" |
| 3+ free disks of mixed sizes, pick "mergerfs + SnapRAID" | name step says parity on the largest disk; no volumes step; schedules sync/scrub/check; plan formats each disk to /mnt/diskN and /mnt/parity1, then `snapraid init` and `mergerfs create /srv/storage ...` |
| Run it | the run window shows each `disk format`, then the first `snapraid sync`; `touch /srv/storage/x` works even on small disks (fstab has `minfreespace=` 5% of the smallest disk, at most 4G); afterwards `bp ls` shows the mergerfs + SnapRAID array `storage`, `bp snapraid ls` the disks |
| ZFS mirror, Encryption `LUKS, key file: unlocks at boot` | plan starts with `luks key create tank`, then `luks format DISK --name tank-1 --key tank` per disk, the pool on `/dev/mapper/tank-N`; run it: it asks for passphrases, so bp configure steps aside and runs the plan on the plain terminal (each format asks for a backup passphrase); reboot: pool comes back unlocked |
| md RAID 1 + LVM, Encryption `passphrase only` | `luks format /dev/md/data --name data_crypt` (asks a passphrase), `lvm vg create data /dev/mapper/data_crypt`; after a reboot `bp luks open data_crypt` then the LV mounts |
| Schedules step: Ctrl+N | a new row; Space on TASK cycles the tasks this array can run (scrub, check, snapshot; SnapRAID: sync, scrub); ID follows (snap-NAME-2 when taken) |
| Tab to TARGET / WHEN / KEEP on a snapshot row, type `tank/media`, `hourly`, `24h 7d` | review has `schedule add ... --target tank/media -r --keep-hourly 24 --keep-daily 7` |
| KEEP `7x`, or a ZFS target outside the pool, then Enter | message says what's wrong; stays on the step |
| Ctrl+D on a row | the row goes away |
| `bp configure` on a box with arrays | one table: ARRAY, DISK, VOLUME, SNAPS, JOBS; each array a block with heavy borders, its name and kind once in the middle; the array's own top volume first; blank disks in a `spare` block at the end; a "Details" box under it; bottom line `✗ N problems · ! N warnings` or `all healthy` |
| Arrows, Tab, PageUp/PageDown, Home/End | the reversed cell moves; Details follows (array, disk, volume) |
| An array or one of its disks | Details shows the disk count, e.g. `tank has 4 disks: 3 ok, 1 faulted` |
| An array with 12+ disks in a short window (e.g. 100x30) | the block scrolls; its name and kind stay in the middle of the visible rows |
| An array with no scrub or check job | yellow `!` on JOBS; Details: `no scrub job for NAME: ... Ctrl+N on JOBS adds it` |
| A degraded array (offline or pull a disk) | red `✗` on the array and the disk (STATE in capitals); Details says what to do (Enter: Repair / Replace) |
| Ctrl+N on JOBS | the schedules step with the missing recommended jobs already in the rows; Enter adds them; the `!` goes away |
| Ctrl+N on VOLUME (ZFS/Btrfs/LVM) | a new volume step for that array; on mergerfs or md the bottom line says why not |
| Ctrl+N on a blank spare disk | `New array · step 1 of 6: Disks` with that disk ticked |
| Enter on an array / disk / volume / job / snapshot | the menu's title says what it is for (`Array Options`, `Disk Options`, `Volume Options`, `Job Options`, `Snapshot Options`); entries are the action only (`Run Now`, `Remove Job`); `Del` / `Ctrl+R` shown only beside entries those keys run |
| Delete on a volume, disk, snapshot or job (menu open or not); Ctrl+R on a job | the destroy / remove / wipe (or run) confirmation, naming the item; nothing runs without it; a cell with no such entry says `nothing on Delete here` |
| Enter on SNAPS | that volume's snapshots: SNAPSHOT, TAKEN, SIZE, BY; ZFS sizes right away, Btrfs shows "measuring" then fills in; Details has the total; Ctrl+N takes one, `p` prunes, Esc back |
| `bp snapshot ls btrfs /srv/X --sizes` | a SIZE per snapshot (exclusive bytes) |
| Enter on JOBS, `j` | the jobs in time order (NEXT, LAST, RESULT); Enter: Run Now / Show Output / Remove Job; `a` all arrays |
| Run Now on a long job (scrub, snapraid sync) | asks, then back to the jobs list at once; LAST shows `running 12%` (or `running, 3 minutes`) in teal and updates by itself every 2 s; the cursor stays put; JOBS on the main screen shows `▶` |
| Quit bp while it runs, `systemctl is-active blockplane-ID.service` | still `active`: closing bp doesn't stop the job |
| Start a job from another shell (`sudo systemctl start blockplane-ID.service`) with bp open | within 20 s it shows as running |
| The job ends | bottom line `ID finished: ok` (or the result), wherever you are |
| Show Output on a job | its last run's output in a window; while it runs, new lines follow; Enter or Esc closes it |
| `bp schedule ls` while a job runs | RESULT `running N%`; `--json` has `running` (start time) and `progress` |
| `bp schedule log ID` | the last run's output; follows while running, ends with `done: ID ok` |
| Colours | column headers and window titles teal (plain cyan without truecolor); `NO_COLOR=1 bp configure` has none |
| After any action | bottom line `✓ WHAT · ▸ N commands (l)`; changed cells marked `●`; `l` lists what ran, Enter shows its output |
| An action that fails | its output opens by itself; the bottom line names the failed command |
| A disk with partitions or a filesystem (e.g. after `bp disk format sdX`) | its own block with its filesystem as a volume; Enter: wipe, zero (mount if unmounted) |
| Enter on its filesystem in VOLUME | Unmount (when mounted) or Mount, plus the disk's wipe and zero |
| Unmount, `y` | `bp disk unmount sdX`; MOUNT shows `-`; its fstab line is gone; `bp disk mount sdX` mounts it again |
| `cd` into the mount in another shell, then Unmount or Wipe | the window warns `... is in use by bash (pid N)`; running it fails at umount, nothing after it ran |
| Wipe a mounted disk | the window shows `bp disk wipe sdX --unmount`, the mount it unmounts and `Type sdX`; then it runs |
| Wipe it (type sdX) | after the run it moves into the spare block as blank |
| Ctrl+N on one spare disk, Enter | the layouts for one disk, then ZFS mirror, raidz1, Btrfs raid1, md RAID 5 + LVM, mergerfs + SnapRAID dimmed with `needs N+ disks (1 picked)`; Enter on one says so |
| Tick a disk that has a filesystem (kept), Enter | every layout but mergerfs + SnapRAID dimmed: `would erase the files on sdX ...` |
| Any layout through to the review, Enter | the confirm window lists the commands and what they erase, `Type sdX`; the right name runs them in the output window; Esc: "cancelled; nothing ran" |
| Any action, e.g. Scrub | a small window titled with the entry picked (`Scrub Now`, `Wipe`): the exact `bp ...` command, plus only warnings and what it erases; `Run it?` then `Confirm [yes|NO]: ` with what you type shown (Tab shows the whole plan); Enter alone or `no` cancels, `y` alone is asked again; `yes` + Enter: a window with the output as it comes, `done`, Enter closes, the screen is read again; no drop to the plain terminal |
| Destroy Volume (a dataset with snapshots, a subvolume, an LV) | no typed name: `Destroy NAME and everything on it? It also destroys N snapshots...` then `Confirm [destroy|NO]: `; the list of what goes with it stays above |
| Destroy Snapshot | `Destroy VOL@NAME?` `Confirm [destroy|NO]: ` |
| Destroy Volume on a Btrfs subvolume that has snapshots (its `.snapshots`) or a subvolume inside | the question adds `It also destroys N snapshots, M subvolumes inside it.` (the `.snapshots` folder itself isn't counted); it deletes them innermost first, then `.snapshots`, then the volume; no `Directory not empty` |
| A long error in the output window | it wraps onto the next lines instead of being cut off |
| Destroy (an array with volumes) | the window shows `bp ... destroy NAME -r`, what it erases (the volumes listed) and `Type NAME to erase everything on it` (no separate `erases: everything on NAME` line), keys on the line below; Enter with a wrong name says so; y alone does nothing; the right name + Enter runs it |
| An action bp refuses (e.g. remove the only disk) | the window shows bp's reason, "nothing will run"; Enter or Esc closes |
| Unlock LUKS volumes | the window says it asks for a passphrase; y: bp configure steps aside, the terminal asks, Enter comes back |
| After a few actions: `cat /var/log/blockplane/configure.log` (as root) or `~/.local/state/blockplane/configure.log` | a timestamped block per action: each `$ bp ...` line, its output, `# done` or `# stopped` |
| Enter on an array | Actions: add a volume, add a schedule, scrub, stop a running scrub, add a disk, grow, export (ZFS) or stop (md), lock (ZFS on LUKS), destroy; Esc closes without quitting |
| Add a disk (with a blank free disk) | second menu of blank disks; picking one shows the window for `bp zfs pool attach POOL sdX` (md: `mdadm add`, Btrfs: `btrfs device add`, LVM: `lvm vg extend`, mergerfs+SnapRAID: `snapraid disk add sdX --mount /mnt/diskN` then `mergerfs branch add`) |
| Grow, `y` | `bp zfs pool expand` / `bp btrfs resize` / `bp mdadm grow --max-size` |
| Enter on a ZFS dataset, Set properties, type `compression=zstd`, Enter, `y` | `bp zfs dataset set POOL/DS compression=zstd` runs |
| Unmount / Mount on a dataset | `bp zfs dataset unmount|mount POOL/DS`; the row's MOUNT updates |
| Unmount on a Btrfs subvolume, an LV, ext4/XFS on md, a mergerfs pool | `bp volume unmount PATH`; MOUNT shows `-`; /etc/fstab has the line as `#bp-unmounted ...`; after a reboot it stays unmounted |
| Mount on that volume | `Mount X at PATH again`; `bp volume mount PATH`; the line is live again and it is mounted (an unmounted mergerfs pool stays on the screen and in `bp ls`, MOUNT `-`, no red ✗, its disks not free) |
| Change Mount on a mounted subvolume, LV, md filesystem, mergerfs pool or ZFS dataset | `Mount at` with the current path; a new path moves it (`bp volume move OLD NEW`): mounted there, fstab line updated, files the same |
| Change Mount to a folder with files, to /usr/x, or of a mergerfs branch disk | refused before anything changes, saying why |
| Change Mount A → B → A; Unmount, Mount at B, Unmount, Mount at A (Btrfs and mergerfs) | each works; `/etc/fstab` has one line for the volume at the end, no `#bp-unmounted` leftovers |
| Change Mount on a mergerfs pool with jobs | the pool keeps its name (from fsname=), its JOBS count and last results stay, `bp schedule run` of its check still works |
| Change Mount on a Btrfs subvolume with a snapshot job | the job's target becomes the new path (`bp schedule ls`), its next run snapshots the new path |
| Mount on an unmounted volume | `Mount at (Enter keeps OLD)`; Enter mounts it where it was; another path moves its fstab line there |
| `cd` into the mount, then Unmount | warns `in use by bash (pid N)`; fails at umount; fstab unchanged |
| Destroy Volume on a mounted subvolume; Destroy an md array with a filesystem mounted on it | the window lists `the mount at PATH (unmounted, its fstab line removed)`; after the confirmation it unmounts, then destroys; with a shell `cd`'d in, it stops at umount and nothing is destroyed |
| A zvol or LV, Resize, type `+` a size | `bp zfs volume resize` / `bp lvm lv resize VG/LV SIZE` with their own checks |
| Snapshot list: Ctrl+N `y`; `p`, type `7d 4w`, `y` | `bp snapshot create zfs POOL/DS`; `bp snapshot prune zfs POOL/DS --keep-daily 7 --keep-weekly 4` (only bp's snapshots go) |
| Snapshot list | `[base]` after the snapshot the live data is based on: ZFS the newest; Btrfs after a rollback the one rolled back to, until a newer one is taken |
| Btrfs: Roll Back | `Snapshot current data before rolling back?` `Confirm [YES|no]: `; Enter alone saves it and rolls back; `no` asks `Destroy data since BASE snapshot?` `Confirm [destroy|NO]: ` (Enter alone cancels, `destroy` rolls back with `--discard-current`) |
| Snapshot list, Enter on a snapshot: Roll back / Clone / Destroy | `bp snapshot rollback|clone|destroy zfs POOL/DS@NAME`, each with its own questions |
| ZFS: Roll back to an older snapshot (newer ones exist) | menu says just `Roll Back`; window titled `Snapshot Rollback`: the command line only (no warning or erases lines), then `Destroy data since NEWEST snapshot? (1 of N+1)` and `Confirm [destroy|NO]: `, destroy + Enter (yes is asked again), then `Destroy T snapshot? (2 of N+1)` for each newer one, newest first; the last destroy runs `bp snapshot rollback zfs X@S --destroy-newer`; Enter alone, no or Esc at any question: nothing runs |
| Enter on a ZFS disk: Take offline `y`, then Bring online `y` | `bp disk offline POOL sdX` (pool degraded, warning), then `bp disk online`; STATE shows OFFLINE between; Details shows the resilver while it runs |
| md disk: Take offline | `bp disk offline ARRAY DEV` (fail + remove); the array gets a Repair action |
| Repair on that array | the window shows the diagnosis and "bring sdX back online"; y runs `bp repair ARRAY --yes`, output follows the rebuild |
| Enter on a disk, Replace (with a blank disk at least as big) | a menu of the blank disks that fit; picking one shows `bp replace ARRAY OLD NEW` with the typed new-disk name |
| Replace on a disk when no blank disk is big enough | no Replace in the menu |
| Btrfs disk: Remove | `bp btrfs device remove ARRAY DEV` (data moves first) |
| Jobs list, Enter on a job: Remove | `bp schedule rm ID`; JOBS count drops |
| The mergerfs + SnapRAID array: destroy | `bp snapraid destroy` then `bp mergerfs destroy MOUNT`; files on the data disks stay |
| Free disks, a blank disk | Actions: new array, format, add to an array (second menu), zero |
| Format on a blank disk | a menu: xfs (default), ext4, btrfs; then the mount point (`/mnt/diskN` filled in; clear it for no mount); the window shows `bp disk format sdX --fs FS [--mount PATH]` |
| `bp disk format` at a terminal | pick the disk, then a numbered filesystem menu (1 xfs, 2 ext4, 3 btrfs), then the mount point |
| Free disks (or All) in the selector, Enter | new array; import a ZFS pool (when `zpool import` sees one); start md arrays (mdadm.conf); unlock LUKS volumes (locked crypttab entries) |
| The system's VG / root LV, the OS disk | nothing destructive in their menus |
| Add to a ZFS pool | volumes step lists what it has; a new dataset name works, an existing one is refused; schedules leave out ones config.json has and say `Already running: scrub (monthly), check (daily), snapshot (daily)`; a pool without a recursive snapshot schedule gets `snap-NEWVOL` for the new dataset (Btrfs: for a new subvolume with its own mount point); plan block "Add to NAME (ZFS pool)" with only the new commands |
| Add to an md array with Btrfs on it (no subvolumes yet) | Volumes tab says "no volumes; Enter adds one"; Enter: Add a volume; Ctrl+N adds a row; plan `btrfs subvolume create NAME SUB` |
| Add to a bare md array or the SnapRAID array | goes straight to schedules; the Volumes tab says an md array alone holds none |
| The mergerfs + SnapRAID array, Volumes tab | one row: the pool's mount (e.g. /srv/storage, mergerfs, size/used) |
| Esc on the first step of a path | back to the start screen |
| `bp disk format sdX` (no mount) or `mkfs.xfs` by hand on a free disk, then `bp configure` | the disk can be ticked; NOTE "xfs, kept: pool only" (or "xfs at PATH, ..." when mounted) |
| Tick it plus an empty disk | layouts: only mergerfs + SnapRAID; name step: parity on the empty disk, "Kept as they are, with their files: sdX"; plan: `disk mount sdX /mnt/diskN` (or its current mount), `disk format` for the empty one |
| Run it | files on the kept disk are still there, under /srv/storage too |
| `bp disk mount sdX` on such a disk | mounted at the next /mnt/diskN, fstab line `UUID=... defaults,nofail 0 2`; again: "already mounted at ..." |
| `bp mergerfs create /srv/pool` with an unmounted formatted disk around | listed under "not selectable" with "mount it with: bp disk mount sdX" |
