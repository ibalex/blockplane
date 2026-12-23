#!/usr/bin/env bash
# Real-storage checks for `bp ls`, `bp disk ls`, `bp check` and the backend commands
# (`bp zfs`, `bp mdadm`, `bp btrfs`): builds one small array of each
# kind on loop devices (sparse files), runs bp, checks its JSON, and removes it all.
#
#   sudo BP_INTEGRATION=1 BP=target/debug/bp tests/integration.sh
#
# Needs root and: zfsutils-linux, mdadm, lvm2, btrfs-progs, xfsprogs, cryptsetup,
# mergerfs, attr, jq. Run it only on a throwaway machine (CI runner or the test VM):
# it writes /etc/snapraid.conf, /etc/fstab and mdadm.conf while it runs (and puts
# them back). Names start with bptest.

set -euo pipefail

[[ "${BP_INTEGRATION:-}" == 1 ]] || { echo "set BP_INTEGRATION=1 to run (it changes this machine)" >&2; exit 2; }
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 2; }
BP="$(readlink -f "${BP:-$(command -v bp)}")"
[[ -x "$BP" ]] || { echo "bp not found; set BP=path/to/bp" >&2; exit 2; }

WORK="$(mktemp -d /var/tmp/bptest.XXXXXX)"
LOOPS=()
FAILED=0

say() { echo "==> $*" >&2; }

cleanup() {
  set +e
  if compgen -G "/etc/systemd/system/blockplane-bptest*" >/dev/null; then
    systemctl disable --now blockplane-bptest-snap.timer 2>/dev/null
    rm -f /etc/systemd/system/blockplane-bptest*
    systemctl daemon-reload
  fi
  umount "$WORK/new_b_sub" "$WORK/new_b" 2>/dev/null
  zpool destroy -f bptest_newz 2>/dev/null
  zpool destroy -f bptest_impz 2>/dev/null
  umount "$WORK/gm" "$WORK/gb" "$WORK/d6" "$WORK/d7" "$WORK/fmt" 2>/dev/null
  zpool destroy -f bptest_gz 2>/dev/null
  mdadm --stop /dev/md/bptest_gm >/dev/null 2>&1
  mdadm --stop /dev/md/bptest_newm >/dev/null 2>&1
  local f
  for f in /etc/fstab /etc/mdadm/mdadm.conf /etc/mdadm.conf /etc/crypttab; do
    if [[ -f "$WORK/saved$f" ]]; then cp "$WORK/saved$f" "$f"; elif [[ -f "$WORK/created$f" ]]; then rm -f "$f"; fi
  done
  umount "$WORK/bclone" 2>/dev/null
  umount "$WORK/pool_mfs" "$WORK/md" "$WORK/lv" "$WORK/bk" 2>/dev/null
  umount "$WORK/pool2" "$WORK/lkb" "$WORK/wt" 2>/dev/null
  umount "$WORK/d3" "$WORK/d4" "$WORK/d5" "$WORK/d7" "$WORK/d1" "$WORK/d2" "$WORK/p1" 2>/dev/null
  zpool destroy -f bptest_tank 2>/dev/null
  vgchange -an bptest_vg >/dev/null 2>&1
  umount "$WORK/lvdata" 2>/dev/null
  umount "$WORK/lvsmall" 2>/dev/null
  vgremove -f bptest_lvm >/dev/null 2>&1
  cryptsetup close bptest_crypt 2>/dev/null
  cryptsetup close bptest_lk 2>/dev/null
  mdadm --stop /dev/md/bptest_md >/dev/null 2>&1
  local l
  for l in "${LOOPS[@]}"; do losetup -d "$l" 2>/dev/null; done
  if [[ -f "$WORK/snapraid.conf.saved" ]]; then
    mv "$WORK/snapraid.conf.saved" /etc/snapraid.conf
  elif [[ -f "$WORK/snapraid.ours" ]]; then
    rm -f /etc/snapraid.conf
  fi
  rm -f /etc/blockplane/keys/bptest_k.key
  rmdir /etc/blockplane/keys /etc/blockplane 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

loop() {
  truncate -s "${2:-512M}" "$WORK/$1.img"
  local l
  l="$(losetup -f --show "$WORK/$1.img")"
  LOOPS+=("$l")
  echo "$l"
}

# loopp NAME [SIZE]: a loop device with partition scanning (for bp disk format).
loopp() {
  truncate -s "${2:-512M}" "$WORK/$1.img"
  local l
  l="$(losetup -fP --show "$WORK/$1.img")"
  LOOPS+=("$l")
  echo "$l"
}

check() {
  local what="$1" filter="$2"
  if jq -e "$filter" "$WORK/ls.json" >/dev/null; then
    echo "  ok    $what"
  else
    echo "  FAIL  $what   ($filter)"
    FAILED=1
  fi
}

arr() { echo ".arrays[] | select(.name == \"$1\")"; }

say "zfs: raidz1 on three loops, a dataset and a zvol"
modprobe zfs 2>/dev/null || true
Z1="$(loop z1)" Z2="$(loop z2)" Z3="$(loop z3)"
zpool create -f -m "$WORK/pool" bptest_tank raidz1 "$Z1" "$Z2" "$Z3"
zfs create bptest_tank/media
zfs create -V 64M bptest_tank/vol

say "mdadm: raid5 on three loops, btrfs with a subvolume on top"
M1="$(loop m1)" M2="$(loop m2)" M3="$(loop m3)"
mdadm --create /dev/md/bptest_md --run --quiet --level=5 --raid-devices=3 --assume-clean "$M1" "$M2" "$M3"
udevadm settle
mkfs.btrfs -q -f /dev/md/bptest_md
mkdir -p "$WORK/md"
mount /dev/md/bptest_md "$WORK/md"
btrfs subvolume create "$WORK/md/@data" >/dev/null
umount "$WORK/md"
mount -o subvol=@data /dev/md/bptest_md "$WORK/md"

say "lvm on luks: one loop, LUKS, a VG with one ext4 LV"
L1="$(loop l1)"
head -c 32 /dev/urandom >"$WORK/key"
cryptsetup luksFormat -q --type luks2 --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file "$WORK/key" "$L1"
cryptsetup open --key-file "$WORK/key" "$L1" bptest_crypt
pvcreate -q /dev/mapper/bptest_crypt
vgcreate -q bptest_vg /dev/mapper/bptest_crypt
lvcreate -q -y -L 128M -n data bptest_vg
mkfs.ext4 -q /dev/bptest_vg/data
mkdir -p "$WORK/lv"
mount /dev/bptest_vg/data "$WORK/lv"

say "btrfs raid1 on two loops"
B1="$(loop b1)" B2="$(loop b2)"
mkfs.btrfs -q -f -L bptest_bk -d raid1 -m raid1 "$B1" "$B2"
udevadm settle
mkdir -p "$WORK/bk"
mount "$B1" "$WORK/bk"

say "mergerfs over two xfs loops, snapraid parity on a third"
D1="$(loop d1)" D2="$(loop d2)" P1="$(loop p1)"
for d in "$D1" "$D2" "$P1"; do mkfs.xfs -q -f "$d"; done
mkdir -p "$WORK/d1" "$WORK/d2" "$WORK/p1" "$WORK/pool_mfs"
mount "$D1" "$WORK/d1"
mount "$D2" "$WORK/d2"
mount "$P1" "$WORK/p1"
mergerfs -o allow_other,category.create=mfs "$WORK/d1:$WORK/d2" "$WORK/pool_mfs"
[[ -f /etc/snapraid.conf ]] && cp /etc/snapraid.conf "$WORK/snapraid.conf.saved"
touch "$WORK/snapraid.ours"
cat >/etc/snapraid.conf <<CONF
parity $WORK/p1/snapraid.parity
content $WORK/d1/.snapraid.content
content $WORK/d2/.snapraid.content
data d1 $WORK/d1/
data d2 $WORK/d2/
CONF
udevadm settle

say "bp ls"
"$BP" ls
"$BP" ls --table
"$BP" ls --tree
"$BP" ls
"$BP" disk ls
"$BP" ls --json >"$WORK/ls.json"

say "checks"
check "zfs pool found and healthy" "$(arr bptest_tank) | .health == \"ok\""
check "zfs layout" "$(arr bptest_tank) | .layout == \"raidz1, 3 disks\""
check "zfs members" "[$(arr bptest_tank) | .disks[0].children[]] | length == 3"
check "zfs zvol" "[$(arr bptest_tank) | .volumes[] | select(.kind == \"zvol\")] | length == 1"
check "md named by /dev/md link" "$(arr bptest_md) | .backends == [\"mdadm\"]"
check "md raid5 of 3" "$(arr bptest_md) | .layout == \"raid5, 3 disks\""
check "md healthy" "$(arr bptest_md) | .health == \"ok\""
check "md has btrfs on top" "$(arr bptest_md) | .layers == [\"btrfs\"]"
check "md subvolume @data mounted" "[$(arr bptest_md) | .volumes[] | select(.name == \"@data\")] | length == 1"
check "lvm vg found" "$(arr bptest_vg) | .backends == [\"lvm\"]"
check "lvm vg healthy (vgs as root)" "$(arr bptest_vg) | .health == \"ok\""
check "lvm pv is luks" "$(arr bptest_vg) | .disks[0].state == \"pv, luks\""
check "lvm lv mounted" "$(arr bptest_vg) | .volumes[0].mountpoint == \"$WORK/lv\""
check "btrfs raid1" "$(arr bptest_bk) | .layout == \"raid1, 2 disks\""
check "btrfs healthy" "$(arr bptest_bk) | .health == \"ok\""
check "mergerfs + snapraid joined" "$(arr pool_mfs) | .backends == [\"mergerfs\", \"snapraid\"]"
check "mergerfs branches" "$(arr pool_mfs) | .layout == \"2 data, 1 parity\""
check "mergerfs healthy" "$(arr pool_mfs) | .health == \"ok\""

say "bp disk ls --json and bp ls ARRAY work"
"$BP" disk ls --json | jq -e '.version == 1 and (.disks | type == "array")' >/dev/null || { echo "  FAIL  disk ls --json"; FAILED=1; }
"$BP" ls bptest_md >/dev/null || { echo "  FAIL  bp ls bptest_md"; FAILED=1; }
if "$BP" ls no_such_array 2>/dev/null; then echo "  FAIL  unknown array should fail"; FAILED=1; fi

# expect_exit CODE DESCRIPTION -- COMMAND...
expect_exit() {
  local want="$1" what="$2" got=0
  shift 3
  "$@" >"$WORK/out.txt" 2>&1 || got=$?
  if [[ "$got" == "$want" ]]; then
    echo "  ok    $what"
  else
    echo "  FAIL  $what   (exit $got, wanted $want)"
    sed 's/^/        /' "$WORK/out.txt"
    FAILED=1
  fi
}

say "bp check on healthy arrays"
expect_exit 0 "check healthy md, lvm, btrfs" -- "$BP" check bptest_md bptest_vg bptest_bk
expect_exit 1 "check warns on a never scrubbed pool" -- "$BP" check bptest_tank
say "bp scrub"
expect_exit 0 "bp scrub alone lists scrub state" -- "$BP" scrub
grep -q "bptest_tank" "$WORK/out.txt" || { echo "  FAIL  scrub list shows the pool"; FAILED=1; }
grep -q "bptest_vg .*nothing to scrub" "$WORK/out.txt" || { echo "  FAIL  scrub list: LVM has nothing to scrub"; FAILED=1; }
expect_exit 0 "bp scrub zfs --follow" -- "$BP" scrub bptest_tank --follow
grep -q "scrub finished, no errors" "$WORK/out.txt" || { echo "  FAIL  zfs scrub result"; FAILED=1; }
expect_exit 0 "check passes after a scrub" -- "$BP" check bptest_tank
expect_exit 0 "bp scrub md --follow (md check)" -- "$BP" scrub bptest_md --follow
grep -q "scrub finished, no errors" "$WORK/out.txt" || { echo "  FAIL  md scrub result"; FAILED=1; }
expect_exit 0 "bp scrub btrfs --follow" -- "$BP" scrub bptest_bk --follow
"$BP" --json scrub | jq -e '.arrays[] | select(.array == "bptest_md") | .last_scrub != null' >/dev/null || { echo "  FAIL  md scrub recorded"; FAILED=1; }
"$BP" check bptest_md | grep -q "no scrub recorded" && { echo "  FAIL  check sees the recorded md scrub"; FAILED=1; }
expect_exit 1 "bp scrub refuses LVM" -- "$BP" scrub bptest_vg
expect_exit 0 "bp scrub --stop with nothing running" -- "$BP" scrub bptest_tank --stop
"$BP" scrub bptest_md >/dev/null && "$BP" scrub bptest_md --stop >/dev/null && sleep 1
[[ "$(cat /sys/block/"$(basename "$(readlink -f /dev/md/bptest_md)")"/md/sync_action)" == idle ]] || { echo "  FAIL  md scrub stopped"; FAILED=1; }
"$BP" check --json bptest_tank | jq -e '.version == 1 and .check.exit == 0' >/dev/null || { echo "  FAIL  check --json"; FAILED=1; }
expect_exit 3 "check of an unknown array is UNKNOWN (3)" -- "$BP" check no_such_array

say "degrade the md array and check bp notices"
mdadm /dev/md/bptest_md --fail "$M2" --quiet
sleep 1
"$BP" ls --json >"$WORK/ls.json"
check "md degraded after --fail" "$(arr bptest_md) | .health == \"degraded\""
check "md faulty member listed" "[$(arr bptest_md) | .disks[] | select(.state == \"faulty\")] | length == 1"
"$BP" ls bptest_md
expect_exit 2 "check is critical on a degraded md" -- "$BP" check bptest_md
"$BP" check bptest_md || true

say "backend commands: bp zfs, bp mdadm, bp btrfs"
# lscheck DESCRIPTION JQ-FILTER: refresh bp ls --json, then check it.
lscheck() { "$BP" ls --json >"$WORK/ls.json"; check "$1" "$2"; }
for f in /etc/fstab /etc/mdadm/mdadm.conf /etc/mdadm.conf /etc/crypttab; do
  if [[ -f "$f" ]]; then mkdir -p "$WORK/saved$(dirname "$f")"; cp "$f" "$WORK/saved$f"
  else mkdir -p "$WORK/created$(dirname "$f")"; touch "$WORK/created$f"; fi
done
NZ1="$(loop nz1)" NZ2="$(loop nz2)" NZ3="$(loop nz3)"
expect_exit 1 "zfs create refuses a disk in use" -- "$BP" --yes zfs pool create bptest_newz mirror "$NZ1" "$Z1"
expect_exit 1 "zfs create needs --yes without a terminal" -- "$BP" zfs pool create bptest_newz mirror "$NZ1" "$NZ2"
expect_exit 0 "zfs pool create (dry run)" -- "$BP" --dry-run zfs pool create bptest_newz mirror "$NZ1" "$NZ2"
expect_exit 0 "zfs pool create" -- "$BP" --yes zfs pool create bptest_newz mirror "$NZ1" "$NZ2" -m "$WORK/newz"
lscheck "ls: new pool is a mirror of 2" "$(arr bptest_newz) | .layout == \"mirror, 2 disks\" and .health == \"ok\""
"$BP" --json zfs pool create bptest_newz mirror "$NZ1" "$NZ2" | jq -e '.plan.changed == false' >/dev/null \
  || { echo "  FAIL  zfs pool create twice should be a no-op"; FAILED=1; }
[[ "$(zfs get -H -o value compression bptest_newz)" == lz4 ]] || { echo "  FAIL  bp's default compression=lz4"; FAILED=1; }
expect_exit 0 "zfs pool add spare" -- "$BP" --yes zfs pool add bptest_newz spare "$NZ3"
lscheck "ls: spare listed" "[$(arr bptest_newz) | .disks[] | select(.name == \"spares\") | .children[]] | length == 1"
NZ4="$(loop nz4)" NZ5="$(loop nz5)" NZS="$(loop nzs 256M)"
expect_exit 1 "zfs pool add refuses a single disk on a mirror pool, even with --force" -- "$BP" --yes zfs pool add bptest_newz "$NZ4" --force
grep -q "bp zfs pool attach" "$WORK/out.txt" || { echo "  FAIL  pool add points to pool attach"; FAILED=1; }
expect_exit 1 "zfs pool attach refuses a smaller disk" -- "$BP" --yes zfs pool attach bptest_newz "$NZS"
expect_exit 1 "zfs pool attach needs --yes without a terminal" -- "$BP" zfs pool attach bptest_newz "$NZ4"
expect_exit 0 "zfs pool attach: a third mirror copy" -- "$BP" --yes zfs pool attach bptest_newz "$NZ4"
lscheck "ls: mirror of 3 after attach" "$(arr bptest_newz) | .layout | startswith(\"mirror, 3 disks\")"
expect_exit 0 "zfs pool offline" -- "$BP" zfs pool offline bptest_newz "$NZ4"
zpool status bptest_newz | grep -q "OFFLINE" || { echo "  FAIL  the disk is offline"; FAILED=1; }
"$BP" --json zfs pool offline bptest_newz "$NZ4" | jq -e '.plan.changed == false' >/dev/null || { echo "  FAIL  offline twice is a no-op"; FAILED=1; }
expect_exit 0 "zfs pool online" -- "$BP" zfs pool online bptest_newz "$NZ4"
zpool status bptest_newz | grep -q "OFFLINE" && { echo "  FAIL  the disk is back online"; FAILED=1; }
expect_exit 0 "bp disk offline (ZFS)" -- "$BP" disk offline bptest_newz "$NZ4"
zpool status bptest_newz | grep -q "OFFLINE" || { echo "  FAIL  bp disk offline took it offline"; FAILED=1; }
"$BP" --json repair bptest_newz | jq -e '.health == "degraded" and .steps[0].step == "online"' >/dev/null || { echo "  FAIL  bp repair offers zpool online"; FAILED=1; "$BP" --json repair bptest_newz; }
expect_exit 0 "bp disk online (ZFS)" -- "$BP" disk online bptest_newz "$NZ4"
zpool status bptest_newz | grep -q "OFFLINE" && { echo "  FAIL  bp disk online brought it back"; FAILED=1; }
expect_exit 0 "bp rebuild bptest_newz --follow" -- "$BP" rebuild bptest_newz --follow
expect_exit 0 "bp rebuild (every array)" -- "$BP" rebuild
grep -q "^bptest_newz: " "$WORK/out.txt" || { echo "  FAIL  bp rebuild lists the pool"; FAILED=1; }
expect_exit 0 "zfs dataset unmount" -- "$BP" zfs dataset unmount bptest_newz
[[ "$(zfs get -H -o value mounted bptest_newz)" == no ]] || { echo "  FAIL  dataset unmounted"; FAILED=1; }
expect_exit 0 "zfs dataset mount" -- "$BP" zfs dataset mount bptest_newz
[[ "$(zfs get -H -o value mounted bptest_newz)" == yes ]] || { echo "  FAIL  dataset mounted again"; FAILED=1; }
# Widening a raidz needs OpenZFS 2.3+: refused before, planned after.
if [[ "$(zpool get -H -o value feature@raidz_expansion bptest_tank 2>/dev/null)" =~ ^(enabled|active)$ ]]; then
  expect_exit 0 "zfs pool attach plans a raidz widen (dry run)" -- "$BP" -n zfs pool attach bptest_tank "$NZ5"
  grep -q "zpool attach bptest_tank raidz1-0" "$WORK/out.txt" || { echo "  FAIL  raidz widen targets the raidz vdev"; FAILED=1; }
else
  expect_exit 1 "zfs pool attach on raidz says it needs OpenZFS 2.3" -- "$BP" -n zfs pool attach bptest_tank "$NZ5"
  grep -q "OpenZFS 2.3" "$WORK/out.txt" || { echo "  FAIL  raidz widen refusal names OpenZFS 2.3"; FAILED=1; }
fi
expect_exit 0 "zfs dataset create" -- "$BP" zfs dataset create bptest_newz/data -o recordsize=1M
lscheck "ls: new dataset listed" "[$(arr bptest_newz) | .volumes[] | select(.name == \"bptest_newz/data\")] | length == 1"
expect_exit 0 "zfs dataset set" -- "$BP" zfs dataset set bptest_newz/data compression=zstd
[[ "$(zfs get -H -o value compression bptest_newz/data)" == zstd ]] || { echo "  FAIL  dataset set compression"; FAILED=1; }
"$BP" --json zfs dataset get bptest_newz/data recordsize | jq -e '.properties[0].value == "1048576"' >/dev/null \
  || { echo "  FAIL  zfs dataset get"; FAILED=1; }
zfs create bptest_newz/data/child
expect_exit 1 "zfs dataset destroy refuses children without --recursive" -- "$BP" --yes zfs dataset destroy bptest_newz/data
grep -q "add --recursive" "$WORK/out.txt" || { echo "  FAIL  dataset destroy names --recursive"; FAILED=1; }
expect_exit 0 "zfs dataset destroy --recursive" -- "$BP" --yes zfs dataset destroy -r bptest_newz/data
lscheck "ls: destroyed dataset gone" "[$(arr bptest_newz) | .volumes[] | select(.name == \"bptest_newz/data\")] | length == 0"
expect_exit 0 "zfs volume create (sparse, 16K blocks)" -- "$BP" zfs volume create bptest_newz/vm1 --size 64M --sparse --block-size 16K
[[ -e /dev/zvol/bptest_newz/vm1 ]] || { udevadm settle; [[ -e /dev/zvol/bptest_newz/vm1 ]]; } || { echo "  FAIL  zvol device appears"; FAILED=1; }
"$BP" --json zfs volume ls | jq -e '.volumes | any(.name == "bptest_newz/vm1" and .sparse and .block_size == 16384)' >/dev/null || { echo "  FAIL  zfs volume ls"; FAILED=1; }
"$BP" --json zfs ls | jq -e '(.volumes | length >= 1) and (.datasets | all(.type == "filesystem"))' >/dev/null || { echo "  FAIL  zfs ls splits datasets and volumes"; FAILED=1; }
expect_exit 0 "zfs volume resize (grow)" -- "$BP" zfs volume resize bptest_newz/vm1 128M
[[ "$(zfs get -Hp -o value volsize bptest_newz/vm1)" == 134217728 ]] || { echo "  FAIL  volume grown"; FAILED=1; }
expect_exit 1 "zfs volume resize refuses to shrink without --shrink" -- "$BP" --yes zfs volume resize bptest_newz/vm1 64M
zfs snapshot bptest_newz/vm1@base
expect_exit 0 "zfs volume clone (no mount/share props on a zvol)" -- "$BP" zfs volume clone bptest_newz/vm1@base bptest_newz/vm2
[[ "$(zfs get -H -o value origin bptest_newz/vm2)" == bptest_newz/vm1@base ]] || { echo "  FAIL  volume clone origin"; FAILED=1; }
expect_exit 1 "zfs dataset destroy points volumes to bp zfs volume destroy" -- "$BP" --yes zfs dataset destroy bptest_newz/vm2
expect_exit 0 "zfs volume destroy (clone)" -- "$BP" --yes zfs volume destroy bptest_newz/vm2
expect_exit 1 "zfs volume destroy refuses snapshots without --recursive" -- "$BP" --yes zfs volume destroy bptest_newz/vm1
expect_exit 0 "zfs volume destroy -r" -- "$BP" --yes zfs volume destroy -r bptest_newz/vm1
expect_exit 0 "zfs pool export" -- "$BP" zfs pool export bptest_newz
lscheck "ls: exported pool gone" "[$(arr bptest_newz)] | length == 0"
expect_exit 0 "zfs pool import" -- "$BP" zfs pool import bptest_newz
lscheck "ls: imported pool back" "[$(arr bptest_newz)] | length == 1"
zfs create bptest_newz/keep
expect_exit 1 "zfs pool destroy refuses datasets without --recursive" -- "$BP" --yes zfs pool destroy bptest_newz
grep -q "bp zfs dataset destroy" "$WORK/out.txt" || { echo "  FAIL  pool destroy hints at dataset destroy"; FAILED=1; }
"$BP" --dry-run --json zfs pool destroy bptest_newz --recursive | jq -e '.plan.destroys | any(test("1 dataset"))' >/dev/null \
  || { echo "  FAIL  pool destroy plan lists the datasets"; FAILED=1; }
expect_exit 0 "zfs pool destroy --recursive" -- "$BP" --yes zfs pool destroy --recursive bptest_newz
lscheck "ls: destroyed pool gone" "[$(arr bptest_newz)] | length == 0"
udevadm settle
for d in "$NZ1" "$NZ2" "$NZ3" "$NZ4"; do
  if blkid -p "$d" >/dev/null 2>&1; then echo "  FAIL  $d still has a signature after pool destroy: $(blkid -p "$d")"; FAILED=1; fi
done

NM1="$(loop nm1)" NM2="$(loop nm2)" NM3="$(loop nm3)"
expect_exit 0 "mdadm create raid1" -- "$BP" --yes mdadm create bptest_newm --level 1 "$NM1" "$NM2"
udevadm settle
MDCONF=/etc/mdadm/mdadm.conf; [[ -d /etc/mdadm ]] || MDCONF=/etc/mdadm.conf
grep -q "/dev/md/bptest_newm" "$MDCONF" || { echo "  FAIL  mdadm.conf has the new array"; FAILED=1; }
lscheck "ls: new md raid1 of 2" "$(arr bptest_newm) | .layout == \"raid1, 2 disks\""
expect_exit 0 "mdadm add spare" -- "$BP" --yes mdadm add bptest_newm "$NM3"
lscheck "ls: md spare listed" "[$(arr bptest_newm) | .disks[] | select(.state == \"spare\")] | length == 1"
expect_exit 0 "mdadm fail" -- "$BP" mdadm fail bptest_newm "$NM1"
lscheck "ls: md failed member listed" "[$(arr bptest_newm) | .disks[] | select(.state == \"faulty\")] | length == 1"
expect_exit 1 "mdadm remove refuses an active member" -- "$BP" mdadm remove bptest_newm "$NM2"
expect_exit 0 "mdadm remove failed member" -- "$BP" mdadm remove bptest_newm "$NM1"
lscheck "ls: removed member gone" "[$(arr bptest_newm) | .disks[] | select(.state == \"faulty\")] | length == 0"
blkid -p "$NM1" >/dev/null 2>&1 && { echo "  FAIL  removed md member still has a superblock"; FAILED=1; }
expect_exit 1 "mdadm destroy without a name: list, no wait" -- "$BP" mdadm destroy </dev/null
grep -q bptest_newm "$WORK/out.txt" || { echo "  FAIL  mdadm destroy lists the arrays"; FAILED=1; }
expect_exit 1 "mdadm fail without a device: list" -- "$BP" mdadm fail bptest_newm </dev/null
grep -q "${NM2#/dev/}" "$WORK/out.txt" || { echo "  FAIL  mdadm fail lists the members"; FAILED=1; }
expect_exit 0 "mdadm destroy" -- "$BP" --yes mdadm destroy bptest_newm
lscheck "ls: destroyed md gone" "[$(arr bptest_newm)] | length == 0"
grep -q "/dev/md/bptest_newm" "$MDCONF" && { echo "  FAIL  mdadm.conf still has the destroyed array"; FAILED=1; }

NB1="$(loop nb1)" NB2="$(loop nb2)"
expect_exit 0 "btrfs create raid1 with mount" -- "$BP" --yes btrfs create "$NB1" "$NB2" -L bptest_newb --mount "$WORK/new_b"
grep -q " $WORK/new_b btrfs " /etc/fstab || { echo "  FAIL  fstab line for the new btrfs"; FAILED=1; }
lscheck "ls: new btrfs raid1 of 2" "$(arr bptest_newb) | .layout == \"raid1, 2 disks\""
expect_exit 0 "btrfs subvolume create with mount" -- "$BP" btrfs subvolume create bptest_newb @sub --mount "$WORK/new_b_sub"
lscheck "ls: subvolume mounted" "[$(arr bptest_newb) | .volumes[] | select(.name == \"@sub\" and .mountpoint == \"$WORK/new_b_sub\")] | length == 1"
expect_exit 0 "volume unmount (subvolume)" -- "$BP" --yes volume unmount "$WORK/new_b_sub"
lscheck "ls: unmounted subvolume still listed" "[$(arr bptest_newb) | .volumes[] | select(.name == \"@sub\" and .mountpoint == null)] | length == 1"
grep -q "^#bp-unmounted .* $WORK/new_b_sub " /etc/fstab || { echo "  FAIL  volume unmount comments the fstab line out"; FAILED=1; }
expect_exit 0 "volume mount (subvolume)" -- "$BP" --yes volume mount "$WORK/new_b_sub"
lscheck "ls: subvolume mounted again" "[$(arr bptest_newb) | .volumes[] | select(.name == \"@sub\" and .mountpoint == \"$WORK/new_b_sub\")] | length == 1"
expect_exit 1 "btrfs subvolume delete without a name: list" -- "$BP" btrfs subvolume delete bptest_newb </dev/null
grep -q "@sub" "$WORK/out.txt" || { echo "  FAIL  subvolume delete lists the subvolumes"; FAILED=1; }
# Mounted: unmounted first, then deleted.
expect_exit 0 "btrfs subvolume delete (mounted)" -- "$BP" --yes btrfs subvolume delete bptest_newb @sub
findmnt "$WORK/new_b_sub" >/dev/null && { echo "  FAIL  subvolume delete unmounted it"; FAILED=1; }
lscheck "ls: deleted subvolume gone" "[$(arr bptest_newb) | .volumes[] | select(.name == \"@sub\")] | length == 0"
grep -q " $WORK/new_b_sub " /etc/fstab && { echo "  FAIL  fstab still mounts the deleted subvolume"; FAILED=1; }
expect_exit 0 "btrfs balance (convert)" -- "$BP" btrfs balance bptest_newb --data single
lscheck "ls: btrfs data profile now single" "$(arr bptest_newb) | .layout | startswith(\"data single\")"
"$BP" --json btrfs ls | jq -e '.arrays | any(.name == "bptest_newb")' >/dev/null || { echo "  FAIL  btrfs ls lists the new filesystem"; FAILED=1; }
expect_exit 0 "bare bp btrfs: list and commands" -- "$BP" btrfs
grep -q "bp btrfs subvolume" "$WORK/out.txt" || { echo "  FAIL  bare bp btrfs shows its commands"; FAILED=1; }
expect_exit 1 "btrfs destroy needs --yes without a terminal" -- "$BP" btrfs destroy bptest_newb
"$BP" btrfs subvolume create bptest_newb @keep >/dev/null
expect_exit 1 "btrfs destroy refuses subvolumes without --recursive" -- "$BP" --yes btrfs destroy bptest_newb
expect_exit 0 "btrfs destroy --recursive (unmounts, forgets fstab, wipes)" -- "$BP" --yes btrfs destroy -r bptest_newb
findmnt "$WORK/new_b" >/dev/null && { echo "  FAIL  destroyed btrfs still mounted"; FAILED=1; }
grep -q " $WORK/new_b btrfs " /etc/fstab && { echo "  FAIL  fstab still has the destroyed btrfs"; FAILED=1; }
for d in "$NB1" "$NB2"; do
  if blkid -p "$d" >/dev/null 2>&1; then echo "  FAIL  $d still has a signature after btrfs destroy"; FAILED=1; fi
done

say "bp lvm"
LV1="$(loop lv1)" LV2="$(loop lv2)" LV3="$(loop lv3)"
expect_exit 1 "lvm vg create needs --yes without a terminal" -- "$BP" lvm vg create bptest_lvm "$LV1"
expect_exit 0 "lvm vg create (one plain disk)" -- "$BP" --yes lvm vg create bptest_lvm "$LV1"
grep -q "no redundancy" "$WORK/out.txt" || { echo "  FAIL  vg on a plain disk warns about redundancy"; FAILED=1; }
lscheck "ls: empty VG listed" "$(arr bptest_lvm) | .backends == [\"lvm\"]"
expect_exit 0 "lvm vg create again: nothing to do" -- "$BP" --yes lvm vg create bptest_lvm "$LV1"
grep -q "nothing to do" "$WORK/out.txt" || { echo "  FAIL  vg create twice is a no-op"; FAILED=1; }
expect_exit 1 "lvm lv create refuses xfs under 300 MB" -- "$BP" lvm lv create bptest_lvm small --size 200M --mount "$WORK/lvdata"
expect_exit 0 "lvm lv create with a mount (xfs)" -- "$BP" lvm lv create bptest_lvm data --size 320M --mount "$WORK/lvdata"
findmnt -n -o FSTYPE "$WORK/lvdata" | grep -q xfs || { echo "  FAIL  LV formatted xfs and mounted"; FAILED=1; }
grep -q "^UUID=.* $WORK/lvdata xfs defaults,nofail 0 2" /etc/fstab || { echo "  FAIL  fstab line for the LV"; FAILED=1; }
"$BP" lvm lv ls bptest_lvm | grep -Eq "data .* xfs " || { echo "  FAIL  lv ls FS column shows xfs"; FAILED=1; }
"$BP" --json volume ls | jq -e '.volumes[] | select(.name == "data" and .fs == "xfs")' >/dev/null || { echo "  FAIL  volume ls json has fs"; FAILED=1; }
expect_exit 0 "lvm vg extend" -- "$BP" --yes lvm vg extend bptest_lvm "$LV2"
"$BP" --json lvm vg ls | jq -e '.vgs[] | select(.vg_name == "bptest_lvm") | .pv_count == "2"' >/dev/null || { echo "  FAIL  vg ls shows 2 PVs"; FAILED=1; }
before="$(df -B1 --output=size "$WORK/lvdata" | tail -1)"
expect_exit 0 "lvm lv resize grows the LV and its xfs" -- "$BP" lvm lv resize bptest_lvm/data 600M
(( $(df -B1 --output=size "$WORK/lvdata" | tail -1) > before )) || { echo "  FAIL  xfs grew with the LV"; FAILED=1; }
expect_exit 1 "lvm lv resize refuses to shrink without --shrink" -- "$BP" --yes lvm lv resize bptest_lvm/data 300M
expect_exit 1 "lvm lv resize refuses to shrink xfs" -- "$BP" --yes lvm lv resize bptest_lvm/data 300M --shrink
grep -q "can only grow" "$WORK/out.txt" || { echo "  FAIL  xfs shrink refusal says it can only grow"; FAILED=1; }
grep -q -- "--shrink" "$WORK/out.txt" && { echo "  FAIL  xfs refusal must not suggest --shrink"; FAILED=1; }
expect_exit 1 "lvm vg reduce refuses a PV holding data" -- "$BP" lvm vg reduce bptest_lvm "$LV1"
grep -q "pvmove" "$WORK/out.txt" || { echo "  FAIL  vg reduce points to pvmove"; FAILED=1; }
expect_exit 0 "lvm vg extend (third PV)" -- "$BP" --yes lvm vg extend bptest_lvm "$LV3"
expect_exit 0 "lvm pvmove" -- "$BP" lvm pvmove "$LV1"
expect_exit 0 "lvm vg reduce" -- "$BP" lvm vg reduce bptest_lvm "$LV1"
pvs "$LV1" >/dev/null 2>&1 && { echo "  FAIL  reduced PV still a PV"; FAILED=1; }
"$BP" --json lvm pv ls | jq -e '[.pvs[] | select(.vg_name == "bptest_lvm")] | length == 2' >/dev/null || { echo "  FAIL  pv ls shows 2 PVs"; FAILED=1; }
expect_exit 0 "lvm lv create thin pool" -- "$BP" lvm lv create bptest_lvm pool --size 100M --thin-pool
expect_exit 0 "lvm lv create thin LV" -- "$BP" lvm lv create bptest_lvm thin1 --size 1G --thin pool
"$BP" --json lvm lv ls bptest_lvm | jq -e '.lvs | any(.lv_name == "thin1" and .pool_lv == "pool")' >/dev/null || { echo "  FAIL  lv ls shows the thin LV in its pool"; FAILED=1; }
expect_exit 0 "lvm lv create ext4" -- "$BP" lvm lv create bptest_lvm small --size 200M --fs ext4 --mount "$WORK/lvsmall"
expect_exit 1 "lvm lv resize: script shrink needs --shrink" -- "$BP" --yes lvm lv resize bptest_lvm/small 120M
before="$(df -B1 --output=size "$WORK/lvsmall" | tail -1)"
expect_exit 0 "lvm lv resize shrinks a mounted ext4 (unmount, shrink, mount)" -- "$BP" --yes lvm lv resize bptest_lvm/small 120M --shrink
findmnt "$WORK/lvsmall" >/dev/null || { echo "  FAIL  shrunk ext4 mounted again"; FAILED=1; }
(( $(df -B1 --output=size "$WORK/lvsmall" | tail -1) < before )) || { echo "  FAIL  ext4 shrank"; FAILED=1; }
expect_exit 0 "lvm lv remove ext4" -- "$BP" --yes lvm lv remove bptest_lvm/small
expect_exit 1 "lvm lv remove of a pool with thin LVs needs --recursive" -- "$BP" --yes lvm lv remove bptest_lvm/pool
expect_exit 0 "lvm lv remove (mounted: unmounted, fstab line removed)" -- "$BP" --yes lvm lv remove bptest_lvm/data
findmnt "$WORK/lvdata" >/dev/null && { echo "  FAIL  removed LV still mounted"; FAILED=1; }
grep -q " $WORK/lvdata " /etc/fstab && { echo "  FAIL  fstab still has the removed LV"; FAILED=1; }
expect_exit 1 "lvm vg destroy refuses LVs without --recursive" -- "$BP" --yes lvm vg destroy bptest_lvm
expect_exit 0 "lvm vg destroy -r" -- "$BP" --yes lvm vg destroy -r bptest_lvm
vgs bptest_lvm >/dev/null 2>&1 && { echo "  FAIL  destroyed VG still there"; FAILED=1; }
for d in "$LV2" "$LV3"; do
  if blkid -p "$d" >/dev/null 2>&1; then echo "  FAIL  $d still has a signature after vg destroy"; FAILED=1; fi
done
expect_exit 0 "bare bp lvm: list and commands" -- "$BP" lvm
grep -q "bp lvm vg" "$WORK/out.txt" || { echo "  FAIL  bare bp lvm shows its commands"; FAILED=1; }

say "replace disks and grow arrays"
# waitfor DESC CMD...: retry CMD for up to 60 s.
waitfor() { local d="$1"; shift; for _ in $(seq 60); do "$@" >/dev/null 2>&1 && return 0; sleep 1; done; echo "  FAIL  timed out: $d"; FAILED=1; }
GZ1="$(loop gz1 256M)" GZ2="$(loop gz2 256M)" GZ3="$(loop gz3)" GZ4="$(loop gz4)" GZS="$(loop gzs 128M)"
zpool create -f -m "$WORK/gz" bptest_gz mirror "$GZ1" "$GZ2"
expect_exit 0 "zfs pool expand with nothing to gain" -- "$BP" zfs pool expand bptest_gz
grep -q "nothing to do" "$WORK/out.txt" || { echo "  FAIL  expand says nothing to do"; FAILED=1; }
expect_exit 1 "zfs pool replace refuses a smaller disk" -- "$BP" --yes zfs pool replace bptest_gz "$GZ1" "$GZS"
expect_exit 0 "zfs pool replace (working disk)" -- "$BP" --yes zfs pool replace bptest_gz "$GZ1" "$GZ3"
zpool wait -t resilver bptest_gz
expect_exit 0 "zfs pool replace (second disk)" -- "$BP" --yes zfs pool replace bptest_gz "${GZ2#/dev/}" "$GZ4"
zpool wait -t resilver bptest_gz
waitfor "old disks leave the pool" bash -c "! zpool status -P bptest_gz | grep -qE '$GZ1|$GZ2'"
before="$(zpool list -Hp -o size bptest_gz)"
expect_exit 0 "zfs pool expand after both disks are bigger" -- "$BP" zfs pool expand bptest_gz
(( $(zpool list -Hp -o size bptest_gz) > before )) || { echo "  FAIL  pool grew after expand"; FAILED=1; sed 's/^/        /' "$WORK/out.txt"; zpool list -v -Hp -o name,size bptest_gz | cat -A; zpool status -P bptest_gz; }
expect_exit 0 "zfs pool destroy (replace test)" -- "$BP" --yes zfs pool destroy -r bptest_gz

GM1="$(loop gm1 256M)" GM2="$(loop gm2 256M)" GM3="$(loop gm3)" GM4="$(loop gm4)" GM5="$(loop gm5)"
expect_exit 0 "mdadm create raid1 (replace test)" -- "$BP" --yes mdadm create bptest_gm --level 1 "$GM1" "$GM2"
mdadm --wait /dev/md/bptest_gm >/dev/null 2>&1 || true
mkfs.ext4 -q /dev/md/bptest_gm && mkdir -p "$WORK/gm" && mount /dev/md/bptest_gm "$WORK/gm"
expect_exit 0 "mdadm replace a working member" -- "$BP" --yes mdadm replace bptest_gm "$GM1" "$GM3"
waitfor "md replace finishes" bash -c "mdadm --detail /dev/md/bptest_gm | grep -q 'faulty.*${GM1}'"
expect_exit 0 "mdadm remove the replaced member" -- "$BP" mdadm remove bptest_gm "$GM1"
mdadm --fail /dev/md/bptest_gm "$GM2" >/dev/null
expect_exit 0 "bp replace a failed md member" -- "$BP" --yes replace bptest_gm "$GM2" "$GM4"
expect_exit 0 "bp rebuild --follow (md recovery)" -- "$BP" rebuild bptest_gm --follow
mdadm --wait /dev/md/bptest_gm >/dev/null 2>&1 || true
lscheck "ls: md has the two new disks" "[$(arr bptest_gm) | .disks[] | select(.state != \"faulty\" and .state != \"spare\")] | length == 2"
expect_exit 0 "bp disk offline (md: fail + remove)" -- "$BP" --yes disk offline bptest_gm "$GM3"
mdadm --detail /dev/md/bptest_gm | grep -q "${GM3}" && { echo "  FAIL  the member left the md array"; FAILED=1; }
expect_exit 1 "bp repair without --yes or a terminal lists the steps" -- "$BP" repair bptest_gm
grep -q "bring ${GM3#/dev/} back online" "$WORK/out.txt" || { echo "  FAIL  bp repair offers to bring the offlined member back"; FAILED=1; cat "$WORK/out.txt"; }
"$BP" --json repair bptest_gm | jq -e '.steps[0].step == "online"' >/dev/null || { echo "  FAIL  bp repair --json"; FAILED=1; }
expect_exit 0 "bp repair --yes (md: add back, follow the rebuild)" -- "$BP" --yes repair bptest_gm
expect_exit 0 "bp repair on a healthy array" -- "$BP" repair bptest_gm
grep -q "Nothing to repair" "$WORK/out.txt" || { echo "  FAIL  healthy array has nothing to repair"; FAILED=1; }
mdadm --detail /dev/md/bptest_gm | grep -q "active sync.*${GM3}" || { echo "  FAIL  the member is back in sync"; FAILED=1; mdadm --detail /dev/md/bptest_gm; }
before="$(df -B1 --output=size "$WORK/gm" | tail -1)"
expect_exit 0 "mdadm grow --max-size grows the ext4 on it" -- "$BP" mdadm grow bptest_gm --max-size
grep -q "resize2fs" "$WORK/out.txt" || { echo "  FAIL  grow --max-size runs resize2fs"; FAILED=1; }
(( $(df -B1 --output=size "$WORK/gm" | tail -1) > before )) || { echo "  FAIL  ext4 grew with the array"; FAILED=1; }
mdadm --wait /dev/md/bptest_gm >/dev/null 2>&1 || true
expect_exit 1 "mdadm grow --raid-devices needs a spare first" -- "$BP" mdadm grow bptest_gm --raid-devices 3
expect_exit 0 "mdadm grow --level 5 (raid1 -> raid5)" -- "$BP" mdadm grow bptest_gm --level 5
mdadm --wait /dev/md/bptest_gm >/dev/null 2>&1 || true
expect_exit 0 "mdadm add a spare for the reshape" -- "$BP" --yes mdadm add bptest_gm "$GM5"
expect_exit 0 "mdadm grow --raid-devices 3" -- "$BP" mdadm grow bptest_gm --raid-devices 3 --backup-file "$WORK/md-backup"
grep -q -- "--filesystem" "$WORK/out.txt" || { echo "  FAIL  reshape note points to grow --filesystem"; FAILED=1; }
mdadm --wait /dev/md/bptest_gm >/dev/null 2>&1 || true
waitfor "reshape finishes" bash -c "! grep -A3 '^md.*bptest_gm\|$(basename "$(readlink -f /dev/md/bptest_gm)")' /proc/mdstat | grep -q reshape"
before="$(df -B1 --output=size "$WORK/gm" | tail -1)"
expect_exit 0 "mdadm grow --filesystem after the reshape" -- "$BP" mdadm grow bptest_gm --filesystem
(( $(df -B1 --output=size "$WORK/gm" | tail -1) > before )) || { echo "  FAIL  ext4 grew after the reshape"; FAILED=1; }
lscheck "ls: md is raid5 on 3 disks" "$(arr bptest_gm) | .layout | startswith(\"raid5, 3 disks\")"
umount "$WORK/gm"
expect_exit 0 "mdadm destroy (replace test)" -- "$BP" --yes mdadm destroy -r bptest_gm

GB1="$(loop gb1 256M)" GB2="$(loop gb2 256M)" GB3="$(loop gb3)" GBS="$(loop gbs 128M)"
expect_exit 0 "btrfs create (replace test)" -- "$BP" --yes btrfs create "$GB1" "$GB2" -L bptest_gb --mount "$WORK/gb"
expect_exit 0 "btrfs resize with nothing to gain" -- "$BP" btrfs resize bptest_gb
expect_exit 1 "btrfs device replace refuses a smaller device" -- "$BP" --yes btrfs device replace bptest_gb "$GB1" "$GBS"
expect_exit 0 "bp replace (Btrfs: btrfs replace)" -- "$BP" --yes replace bptest_gb "$GB1" "$GB3"
grep -q "bp btrfs resize" "$WORK/out.txt" || { echo "  FAIL  replace with a bigger device points to resize"; FAILED=1; }
expect_exit 0 "bp rebuild --follow (btrfs replace)" -- "$BP" rebuild bptest_gb --follow
expect_exit 1 "bp disk offline refuses Btrfs (points to device remove)" -- "$BP" disk offline bptest_gb "$GB2"
grep -q "btrfs device remove" "$WORK/out.txt" || { echo "  FAIL  offline on Btrfs points to device remove"; FAILED=1; }
waitfor "btrfs replace finishes" bash -c "btrfs replace status -1 '$WORK/gb' | grep -q finished"
expect_exit 0 "btrfs resize" -- "$BP" btrfs resize bptest_gb
btrfs filesystem show --raw "$WORK/gb" | grep -q "size 536870912 .*${GB3}" || { echo "  FAIL  btrfs uses all of the new device"; FAILED=1; }
expect_exit 0 "btrfs destroy (replace test)" -- "$BP" --yes btrfs destroy -r bptest_gb

say "bp luks"
expect_exit 0 "luks key create (plain)" -- "$BP" luks key create bptest_k
[[ "$(stat -c %a /etc/blockplane/keys/bptest_k.key)" == 400 && "$(stat -c %s /etc/blockplane/keys/bptest_k.key)" == 64 ]] || { echo "  FAIL  stored key is 64 bytes, mode 400"; FAILED=1; }
"$BP" --json luks key ls | jq -e '.keys | any(.name == "bptest_k" and .unlocks_at_boot)' >/dev/null || { echo "  FAIL  luks key ls shows the key"; FAILED=1; }
expect_exit 1 "luks key create refuses an existing name" -- "$BP" luks key create bptest_k
expect_exit 1 "luks key create --passphrase needs a terminal" -- "$BP" luks key create bptest_k2 --passphrase </dev/null
NL="$(loop nl 256M)"
head -c 64 /dev/urandom >"$WORK/lk.key"; head -c 64 /dev/urandom >"$WORK/lk2.key"; chmod 600 "$WORK"/lk*.key
expect_exit 1 "luks format without a key file or terminal" -- "$BP" --yes luks format "$NL" </dev/null
expect_exit 0 "luks format with a key file, opened, in crypttab" -- "$BP" --yes luks format "$NL" --name bptest_lk --key-file "$WORK/lk.key"
[[ -e /dev/mapper/bptest_lk ]] || { echo "  FAIL  luks volume open after format"; FAILED=1; }
grep -q "^bptest_lk UUID=" /etc/crypttab || { echo "  FAIL  crypttab line for the luks volume"; FAILED=1; }
"$BP" luks ls --json | jq -e '[.luks[] | select(.name == "bptest_lk" and .open == "bptest_lk" and .key_slots == 1)] | length == 1' >/dev/null \
  || { echo "  FAIL  luks ls shows it open with one key slot"; FAILED=1; }
expect_exit 1 "luks key remove refuses the last key" -- "$BP" luks key remove bptest_lk --key-file "$WORK/lk2.key"
expect_exit 0 "luks key add (key file)" -- "$BP" luks key add bptest_lk --key-file "$WORK/lk2.key"
expect_exit 1 "luks key remove refuses crypttab's key" -- "$BP" luks key remove bptest_lk --key-file "$WORK/lk.key"
expect_exit 0 "luks close" -- "$BP" luks close bptest_lk
[[ -e /dev/mapper/bptest_lk ]] && { echo "  FAIL  luks volume closed"; FAILED=1; }
expect_exit 0 "luks open (key from crypttab)" -- "$BP" luks open bptest_lk
# Make it a volume that waits for `bp luks open`, as passphrase-only ones are.
sed -i 's/^\(bptest_lk .*\) luks,nofail$/\1 luks,noauto,nofail/' /etc/crypttab
expect_exit 0 "btrfs create on the open LUKS volume" -- "$BP" --yes btrfs create /dev/mapper/bptest_lk -L bptest_lkb --mount "$WORK/lkb"
findmnt -t btrfs "$WORK/lkb" >/dev/null || { echo "  FAIL  btrfs on LUKS mounted"; FAILED=1; }
grep -q " $WORK/lkb btrfs defaults,noatime,noauto,nofail " /etc/fstab || { echo "  FAIL  fstab line on a late-unlocking LUKS volume is noauto,nofail"; FAILED=1; }
umount "$WORK/lkb"
expect_exit 0 "luks close (late volume)" -- "$BP" luks close bptest_lk
expect_exit 0 "luks open mounts what fstab has on it" -- "$BP" luks open bptest_lk
findmnt -t btrfs "$WORK/lkb" >/dev/null || { echo "  FAIL  luks open mounted the noauto btrfs"; FAILED=1; }
# One-device Btrfs is a filesystem, not an array (spec 8): check the label instead.
[[ "$(blkid -s LABEL -o value /dev/mapper/bptest_lk)" == bptest_lkb ]] || { echo "  FAIL  btrfs label on the LUKS volume"; FAILED=1; }
expect_exit 1 "luks close refuses while btrfs on it is mounted" -- "$BP" luks close bptest_lk
expect_exit 0 "btrfs destroy on LUKS" -- "$BP" --yes btrfs destroy bptest_lkb
expect_exit 0 "luks header backup" -- "$BP" luks header backup bptest_lk -o "$WORK/lk.hdr"
[[ -s "$WORK/lk.hdr" ]] || { echo "  FAIL  luks header backup written"; FAILED=1; }
expect_exit 1 "luks destroy without a name: list" -- "$BP" luks destroy </dev/null
grep -q bptest_lk "$WORK/out.txt" || { echo "  FAIL  luks destroy lists the volumes"; FAILED=1; }
expect_exit 0 "luks destroy" -- "$BP" --yes luks destroy bptest_lk
grep -q "^bptest_lk " /etc/crypttab && { echo "  FAIL  crypttab still has the destroyed volume"; FAILED=1; }
if blkid -p "$NL" >/dev/null 2>&1; then echo "  FAIL  $NL still has a signature after luks destroy"; FAILED=1; fi

say "flat lists: bp array ls, bp volume ls"
"$BP" array ls --json | jq -e '[.arrays[] | select(.name == "bptest_tank" and .disks == 3 and .free > 0)] | length == 1' >/dev/null \
  || { echo "  FAIL  array ls: bptest_tank with 3 disks and free space"; FAILED=1; }
"$BP" volume ls --json | jq -e '[.volumes[] | select(.name == "bptest_tank/media" and .array == "bptest_tank")] | length == 1' >/dev/null \
  || { echo "  FAIL  volume ls: bptest_tank/media on bptest_tank"; FAILED=1; }
"$BP" volume ls --json | jq -e '[.volumes[] | select(.type == "lv" and .array == "bptest_vg" and .size > 0)] | length >= 1' >/dev/null \
  || { echo "  FAIL  volume ls: LV with its own size"; FAILED=1; }

say "bp snapshot on zfs and btrfs"
# snapcount BACKEND VOLUME JQ-SELECT: how many snapshots of VOLUME match.
snapcount() { "$BP" snapshot ls --json "$1" "$2" | jq "[.snapshots[] | select($3)] | length"; }
expect_exit 0 "snapshot create (zfs)" -- "$BP" snapshot create zfs bptest_tank/media
[[ "$(snapcount zfs bptest_tank/media '.managed and .label == "manual"')" == 1 ]] || { echo "  FAIL  zfs manual snapshot listed"; FAILED=1; }
echo before >"$WORK/pool/media/file"
ZS="$("$BP" snapshot ls --json zfs bptest_tank/media | jq -r '.snapshots[-1].id')"
zfs snapshot bptest_tank/media@by-hand
echo after >"$WORK/pool/media/file"
expect_exit 1 "zfs rollback refuses past newer snapshots" -- "$BP" --yes snapshot rollback zfs "$ZS"
"$BP" --yes snapshot rollback zfs bptest_tank/media@by-hand >/dev/null || { echo "  FAIL  zfs rollback"; FAILED=1; }
[[ "$(cat "$WORK/pool/media/file")" == before ]] || { echo "  FAIL  zfs rollback restored the file"; FAILED=1; }
expect_exit 0 "snapshot create --label t" -- "$BP" snapshot create zfs bptest_tank/media --label t
sleep 1
expect_exit 0 "snapshot create --label t again" -- "$BP" snapshot create zfs bptest_tank/media --label t
expect_exit 0 "snapshot prune keeps the newest per day" -- "$BP" snapshot prune zfs bptest_tank/media --label t --keep-daily 1
[[ "$(snapcount zfs bptest_tank/media '.label == "t"')" == 1 ]] || { echo "  FAIL  prune left one t snapshot"; FAILED=1; }
[[ "$(snapcount zfs bptest_tank/media '.name == "by-hand" or .label == "manual"')" == 2 ]] || { echo "  FAIL  prune kept manual and hand-made snapshots"; FAILED=1; }
expect_exit 0 "snapshot destroy (zfs)" -- "$BP" --yes snapshot destroy zfs bptest_tank/media@by-hand
[[ "$(snapcount zfs bptest_tank/media '.name == "by-hand"')" == 0 ]] || { echo "  FAIL  zfs snapshot destroyed"; FAILED=1; }
expect_exit 0 "zfs dataset clone (not mounted, not shared)" -- "$BP" zfs dataset clone "$ZS" bptest_tank/media-tmp
[[ "$(zfs get -Ho value mounted,canmount,sharenfs bptest_tank/media-tmp | tr '\n' ' ')" == "no noauto off " ]] \
  || { echo "  FAIL  clone defaults: unmounted, noauto, unshared"; FAILED=1; }
"$BP" --yes zfs dataset destroy bptest_tank/media-tmp >/dev/null || { echo "  FAIL  clone destroyed"; FAILED=1; }
expect_exit 0 "zfs dataset clone --mount" -- "$BP" zfs dataset clone "$ZS" bptest_tank/media-old --mount "$WORK/clone"
# $ZS was taken before "file" was written, so the clone (mounted) doesn't have it.
[[ "$(zfs get -Ho value mounted bptest_tank/media-old)" == yes && ! -e "$WORK/clone/file" ]] \
  || { echo "  FAIL  clone mounted with the snapshot's contents"; FAILED=1; }
expect_exit 0 "zfs dataset clone again: nothing to do" -- "$BP" zfs dataset clone "$ZS" bptest_tank/media-old
expect_exit 0 "zfs dataset promote" -- "$BP" zfs dataset promote bptest_tank/media-old
[[ "$(zfs get -Ho value origin bptest_tank/media)" == bptest_tank/media-old@* ]] || { echo "  FAIL  media depends on the promoted clone"; FAILED=1; }
expect_exit 0 "zfs dataset promote back" -- "$BP" zfs dataset promote bptest_tank/media
expect_exit 0 "zfs dataset promote: not a clone" -- "$BP" zfs dataset promote bptest_tank/media
"$BP" --yes zfs dataset destroy bptest_tank/media-old >/dev/null || { echo "  FAIL  clone destroyed"; FAILED=1; }
expect_exit 0 "snapshot clone (zfs, default name)" -- "$BP" snapshot clone zfs "$ZS"
ZC="bptest_tank/media-clone-${ZS#*@blockplane-zfs-}"
[[ "$(zfs get -Ho value mounted,sharenfs "$ZC" | tr '\n' ' ')" == "no off " ]] || { echo "  FAIL  snapshot clone (zfs) unmounted, unshared"; FAILED=1; }
"$BP" --yes zfs dataset destroy "$ZC" >/dev/null || { echo "  FAIL  zfs snapshot clone destroyed"; FAILED=1; }
[[ "$("$BP" snapshot ls -a --json | jq '[.snapshots[] | select(.volume == "bptest_tank/media")] | length')" -gt 0 ]] \
  || { echo "  FAIL  snapshot ls -a includes ZFS snapshots"; FAILED=1; }
expect_exit 1 "snapshot clone picker without a terminal" -- "$BP" snapshot clone zfs bptest_tank/media
grep -q "${ZS#*@}" "$WORK/out.txt" || { echo "  FAIL  snapshot clone picker lists the snapshots"; FAILED=1; }

expect_exit 0 "snapshot create (btrfs)" -- "$BP" snapshot create btrfs "$WORK/md"
echo before >"$WORK/md/file"
sleep 1
expect_exit 0 "snapshot create (btrfs) with the file" -- "$BP" snapshot create btrfs "$WORK/md" --label t
BS="$("$BP" snapshot ls --json btrfs "$WORK/md" | jq -r '[.snapshots[] | select(.label == "t")][0].id')"
echo after >"$WORK/md/file"
# subvolid NAME: the id of a top-level subvolume of the $WORK/md filesystem.
subvolid() { btrfs subvolume list "$WORK/md" | awk -v n="$1" '$NF == n { print $2 }'; }
expect_exit 0 "snapshot clone (btrfs) --mount" -- "$BP" snapshot clone btrfs "$BS" bptest-clone --mount "$WORK/bclone"
[[ "$(cat "$WORK/bclone/file" 2>/dev/null)" == before ]] || { echo "  FAIL  btrfs clone mounted with the snapshot's files"; FAILED=1; }
echo changed >"$WORK/bclone/file" || { echo "  FAIL  btrfs clone writable"; FAILED=1; }
[[ "$(cat "$WORK/md/file")" == after ]] || { echo "  FAIL  btrfs original untouched by clone"; FAILED=1; }
umount "$WORK/bclone"
btrfs subvolume delete --subvolid "$(subvolid bptest-clone)" "$WORK/md" >/dev/null || { echo "  FAIL  btrfs clone deleted"; FAILED=1; }
expect_exit 0 "snapshot clone (btrfs, default name)" -- "$BP" snapshot clone btrfs "$BS"
BC="$(btrfs subvolume list "$WORK/md" | awk '$NF ~ /-clone-t-/ { print $NF }')"
if [[ -z "$BC" ]] || findmnt -rno TARGET -O "subvol=/$BC" >/dev/null; then echo "  FAIL  btrfs default clone made, not mounted"; FAILED=1; fi
[[ -n "$BC" ]] && btrfs subvolume delete --subvolid "$(subvolid "$BC")" "$WORK/md" >/dev/null
expect_exit 0 "snapshot rollback (btrfs)" -- "$BP" --yes snapshot rollback btrfs "$BS"
[[ "$(cat "$WORK/md/file")" == before ]] || { echo "  FAIL  btrfs rollback restored the file"; FAILED=1; }
[[ "$(snapcount btrfs "$WORK/md" '.managed')" == 3 ]] || { echo "  FAIL  btrfs snapshots still listed after rollback, plus the saved current data"; FAILED=1; }
[[ "$(cat "$WORK"/md/.snapshots/blockplane-btrfs-pre-rollback-*/file 2>/dev/null)" == after ]] || { echo "  FAIL  btrfs rollback saved the current data as a snapshot"; FAILED=1; }
btrfs subvolume list "$WORK/md" | grep -q '\.pre-rollback-' && { echo "  FAIL  btrfs old subvolume deleted after the rollback"; FAILED=1; }
"$BP" snapshot ls --json btrfs "$WORK/md" | jq -e --arg n "${BS#*@}" '[.snapshots[] | select(.base) | .name] == [$n]' >/dev/null \
  || { echo "  FAIL  btrfs base is the snapshot rolled back to"; FAILED=1; }
expect_exit 0 "snapshot destroy (btrfs)" -- "$BP" --yes snapshot destroy btrfs "$BS"
[[ "$(snapcount btrfs "$WORK/md" '.label == "t"')" == 0 ]] || { echo "  FAIL  btrfs snapshot destroyed"; FAILED=1; }
"$BP" snapshot ls --json zfs | jq -e '[.snapshots[].volume] | index("'"$WORK/md"'") == null' >/dev/null \
  || { echo "  FAIL  snapshot ls zfs lists only zfs"; FAILED=1; }
expect_exit 1 "zfs pool destroy without a name: list" -- "$BP" zfs pool destroy </dev/null
grep -q bptest_tank "$WORK/out.txt" || { echo "  FAIL  zfs pool destroy lists the pools"; FAILED=1; }
expect_exit 1 "zfs dataset clone without args: list" -- "$BP" --no-input zfs dataset clone
grep -q bptest_tank/media "$WORK/out.txt" || { echo "  FAIL  zfs dataset clone lists the datasets"; FAILED=1; }
expect_exit 64 "snapshot create needs the backend" -- "$BP" snapshot create bptest_tank/media
expect_exit 1 "snapshot create: target doesn't match the backend" -- "$BP" snapshot create btrfs bptest_tank/media
expect_exit 1 "snapshot create: zfs takes a dataset, not a path" -- "$BP" snapshot create zfs "$WORK/md"
"$BP" snapshot ls --json btrfs | jq -e '[.snapshots[].volume] | index("'"$WORK/md"'") != null' >/dev/null \
  || { echo "  FAIL  snapshot ls btrfs lists the btrfs subvolume"; FAILED=1; }
expect_exit 1 "snapshot rollback without a snapshot, no terminal: lists and fails" -- "$BP" snapshot rollback zfs bptest_tank/media
grep -q 'blockplane-zfs-' "$WORK/out.txt" || { echo "  FAIL  rollback listed the snapshots"; FAILED=1; }
expect_exit 1 "snapshot create without a target, no terminal: lists and fails" -- "$BP" snapshot create
grep -q 'zfs *bptest_tank/media' "$WORK/out.txt" || { echo "  FAIL  create listed the targets"; FAILED=1; }
"$BP" snapshot targets --json | jq -e '[.targets[] | .backend + " " + .target] | (index("zfs bptest_tank/media") != null) and (index("btrfs '"$WORK/md"'") != null)' >/dev/null \
  || { echo "  FAIL  snapshot targets lists zfs and btrfs"; FAILED=1; }

if [[ -d /run/systemd/system ]]; then
  say "bp schedule"
  cat >"$WORK/config.json" <<JSON
{ "version": 1, "schedules": [
  { "id": "bptest-snap", "task": "snapshot", "backend": "zfs", "target": "bptest_tank/media", "when": "hourly",
    "keep": { "hourly": 2 } } ] }
JSON
  expect_exit 0 "schedule apply" -- "$BP" schedule apply --config "$WORK/config.json"
  systemctl is-enabled --quiet blockplane-bptest-snap.timer || { echo "  FAIL  timer enabled"; FAILED=1; }
  "$BP" schedule ls --json --config "$WORK/config.json" | jq -e '.schedules[0].state == "installed" and .schedules[0].next != null' >/dev/null \
    || { echo "  FAIL  schedule ls installed with a next run"; FAILED=1; }
  "$BP" --json schedule apply --config "$WORK/config.json" | jq -e '.plan.changed == false' >/dev/null \
    || { echo "  FAIL  schedule apply twice is a no-op"; FAILED=1; }
  expect_exit 0 "schedule run" -- "$BP" schedule run bptest-snap --config "$WORK/config.json"
  [[ "$(snapcount zfs bptest_tank/media '.label == "bptest-snap"')" == 1 ]] || { echo "  FAIL  scheduled snapshot taken"; FAILED=1; journalctl -u blockplane-bptest-snap.service --no-pager | tail -20; }
  echo '{ "version": 1, "schedules": [] }' >"$WORK/config.json"
  expect_exit 0 "schedule apply removes old timers" -- "$BP" schedule apply --config "$WORK/config.json"
  [[ -e /etc/systemd/system/blockplane-bptest-snap.timer ]] && { echo "  FAIL  old timer removed"; FAILED=1; }
  # bp schedule add / remove write the config and the timers in one go.
  echo '{ "version": 1, "check": { "usage_warning": 80 }, "schedules": [] }' >"$WORK/config.json"
  expect_exit 0 "schedule add (scrub, all flags)" -- "$BP" schedule add bptest-scrub --task scrub --target bptest_bk --when monthly --config "$WORK/config.json"
  jq -e '.check.usage_warning == 80 and (.schedules[0] | .id == "bptest-scrub" and .target == "bptest_bk")' "$WORK/config.json" >/dev/null \
    || { echo "  FAIL  schedule add kept other keys and wrote the schedule"; FAILED=1; }
  systemctl is-enabled --quiet blockplane-bptest-scrub.timer || { echo "  FAIL  added schedule's timer enabled"; FAILED=1; }
  grep -q "scrub bptest_bk --follow" /etc/systemd/system/blockplane-bptest-scrub.service || { echo "  FAIL  scrub unit runs bp scrub --follow"; FAILED=1; }
  expect_exit 1 "schedule add refuses a duplicate id" -- "$BP" schedule add bptest-scrub --task check --when daily --config "$WORK/config.json"
  expect_exit 1 "schedule add refuses a bad calendar" -- "$BP" schedule add x --task check --when "not a time" --config "$WORK/config.json"
  expect_exit 0 "schedule run (scrub)" -- "$BP" schedule run bptest-scrub --config "$WORK/config.json"
  expect_exit 0 "schedule remove" -- "$BP" schedule remove bptest-scrub --config "$WORK/config.json"
  [[ -e /etc/systemd/system/blockplane-bptest-scrub.timer ]] && { echo "  FAIL  removed schedule's timer gone"; FAILED=1; }
  jq -e '.schedules == []' "$WORK/config.json" >/dev/null || { echo "  FAIL  schedule removed from the config"; FAILED=1; }
fi

say "bp config export"
expect_exit 0 "config export to a file" -- "$BP" config export -o "$WORK/export.json" --config "$WORK/config.json"
jq -e '.kind == "blockplane-export" and (.arrays | map(.name) | index("bptest_tank") != null)
       and (.disks | length > 0) and (.snapshots | length > 0)
       and (.zfs.dataset_properties | type == "array") and (.scrubs | map(.array) | index("bptest_tank") != null)
       and (.config == null or .config.version == 1)' "$WORK/export.json" >/dev/null || { echo "  FAIL  export has arrays, disks, snapshots, zfs props, scrubs, config"; FAILED=1; }
"$BP" config export --no-snapshots | jq -e '.snapshots == null' >/dev/null || { echo "  FAIL  export --no-snapshots"; FAILED=1; }
expect_exit 0 "config script of this box's own export" -- "$BP" config script "$WORK/export.json" --config "$WORK/config.json"
grep -q "^# already on this box: bp zfs pool create bptest_tank" "$WORK/out.txt" || { echo "  FAIL  script comments out what is here"; FAILED=1; }
if grep -q "^bp zfs pool create bptest_tank" "$WORK/out.txt"; then echo "  FAIL  script doesn't remake an existing pool"; FAILED=1; fi

expect_exit 1 "configure without a terminal says what to use instead" -- "$BP" configure
grep -q "needs a terminal" "$WORK/out.txt" || { echo "  FAIL  configure explains it needs a terminal"; FAILED=1; }

say "bp config script: a pool and a Btrfs made again from an export"
I1="$(loop i1)" I2="$(loop i2)" I3="$(loop i3)" I4="$(loop i4)"
"$BP" --yes zfs pool create bptest_impz mirror "$I1" "$I2" -m "$WORK/impz" >/dev/null
"$BP" zfs dataset create bptest_impz/docs -o compression=zstd >/dev/null
mkdir -p "$WORK/impb"
"$BP" --yes btrfs create "$I3" "$I4" -L bptest_impb --mount "$WORK/impb" >/dev/null
"$BP" btrfs subvolume create bptest_impb sub1 >/dev/null
"$BP" config export -o "$WORK/imp.json" --no-snapshots --config "$WORK/none.json"
"$BP" --yes zfs pool destroy bptest_impz -r >/dev/null
"$BP" --yes btrfs destroy bptest_impb -r >/dev/null
jq '.config = {"version": 1, "schedules": [{"id": "snap-impdocs", "task": "snapshot", "backend": "zfs",
     "target": "bptest_impz/docs", "when": "daily", "keep": {"daily": 3}}]}' "$WORK/imp.json" >"$WORK/imp2.json"
mv "$WORK/imp2.json" "$WORK/imp.json"
expect_exit 0 "config script -o" -- "$BP" config script "$WORK/imp.json" -o "$WORK/rebuild.sh" --config "$WORK/impcfg.json"
[[ -x "$WORK/rebuild.sh" ]] || { echo "  FAIL  script file is executable"; FAILED=1; }
grep -q "^# ==== ZFS pool bptest_impz (mirror" "$WORK/rebuild.sh" || { echo "  FAIL  script has a block per array"; FAILED=1; }
grep -q "^bp btrfs create" "$WORK/rebuild.sh" || { echo "  FAIL  script makes the Btrfs again"; sed 's/^/        /' "$WORK/rebuild.sh"; FAILED=1; }
grep -q "no stable disk id" "$WORK/rebuild.sh" || { echo "  FAIL  script notes loop disks have no by-id"; FAILED=1; }
awk '/^# ==== ZFS pool bptest_impz/{b=1} /^# ==== Btrfs/{b=0} b' "$WORK/rebuild.sh" | grep -q "^bp schedule add snap-impdocs" || { echo "  FAIL  schedule in its array's block"; FAILED=1; }
sed -e "s|^bp schedule add \(.*\)$|bp schedule add \1 --config $WORK/impcfg.json|" -e "s|^bp |$BP -y |" "$WORK/rebuild.sh" >"$WORK/rebuild-ci.sh"
expect_exit 0 "run the generated script" -- sh "$WORK/rebuild-ci.sh"
[[ "$(zfs get -H -o value compression bptest_impz/docs 2>/dev/null)" == zstd ]] || { echo "  FAIL  script made the dataset with its property"; FAILED=1; }
zpool status bptest_impz 2>/dev/null | grep -q mirror || { echo "  FAIL  script made the pool as a mirror"; FAILED=1; }
"$BP" --json volume ls | jq -e '.volumes[] | select(.array == "bptest_impb" and .name == "sub1")' >/dev/null || { echo "  FAIL  script made the subvolume"; FAILED=1; }
jq -e '.schedules | map(.id) == ["snap-impdocs"]' "$WORK/impcfg.json" >/dev/null || { echo "  FAIL  script added the schedule"; FAILED=1; }
"$BP" config script "$WORK/imp.json" --config "$WORK/impcfg.json" >"$WORK/again.sh"
if grep -q "^bp " "$WORK/again.sh"; then echo "  FAIL  script after the rebuild has only comments"; FAILED=1; fi
"$BP" --yes schedule rm snap-impdocs --config "$WORK/impcfg.json" >/dev/null
"$BP" --yes zfs pool destroy bptest_impz -r >/dev/null
"$BP" --yes btrfs destroy bptest_impb -r >/dev/null

say "bp snapraid"
for i in $(seq 1 60); do echo "$i" >"$WORK/d1/f$i"; done
echo keep >"$WORK/d2/keep"
"$BP" --json snapraid ls | jq -e '.arrays | length >= 1' >/dev/null || { echo "  FAIL  snapraid ls lists the array"; FAILED=1; }
expect_exit 0 "bare bp snapraid: list and commands" -- "$BP" snapraid
grep -q "bp snapraid disk" "$WORK/out.txt" || { echo "  FAIL  bare bp snapraid shows its commands"; FAILED=1; }
expect_exit 0 "snapraid sync (first)" -- "$BP" snapraid sync
"$BP" --json snapraid sync | jq -e '.plan.changed == false' >/dev/null || { echo "  FAIL  snapraid sync again: nothing to do"; FAILED=1; }
rm -f "$WORK"/d1/f*
expect_exit 1 "snapraid sync stops past --max-deleted" -- "$BP" snapraid sync
expect_exit 0 "snapraid sync --force" -- "$BP" snapraid sync --force
expect_exit 0 "snapraid scrub" -- "$BP" snapraid scrub --percent 100 --older-than 0
expect_exit 0 "snapraid fix --bad-blocks" -- "$BP" snapraid fix --bad-blocks
"$BP" --json snapraid diff | jq -e '.diff.added == 0 and .diff.removed == 0' >/dev/null || { echo "  FAIL  snapraid diff --json counts"; FAILED=1; }
D3="$(loop d3)"; mkfs.xfs -q -f "$D3"; mkdir -p "$WORK/d3"; mount "$D3" "$WORK/d3"
expect_exit 0 "snapraid disk add" -- "$BP" snapraid disk add "$WORK/d3"
grep -q "^data d3 $WORK/d3/" /etc/snapraid.conf || { echo "  FAIL  snapraid.conf has the added disk"; FAILED=1; }
D7="$(loopp d7)"
expect_exit 0 "snapraid disk add of a bare disk (format, mount, add)" -- "$BP" --yes snapraid disk add "$D7" --mount "$WORK/d7"
findmnt -n -o FSTYPE "$WORK/d7" | grep -q xfs || { echo "  FAIL  bare disk formatted xfs and mounted"; FAILED=1; }
grep -q "^data d[0-9]* $WORK/d7/" /etc/snapraid.conf || { echo "  FAIL  snapraid.conf has the formatted disk"; FAILED=1; }
echo "keep me" >"$WORK/d2/keep.txt"
expect_exit 0 "snapraid sync with the new disk" -- "$BP" snapraid sync
D8="$(loopp d8)"
expect_exit 0 "bp replace a SnapRAID data disk (format, mount in place, fix)" -- "$BP" --yes replace pool_mfs "$WORK/d2" "$D8"
findmnt -n -o SOURCE "$WORK/d2" | grep -q "$(basename "$D8")" || { echo "  FAIL  d2 is now the new disk"; FAILED=1; sed 's/^/        /' "$WORK/out.txt"; }
[[ "$(cat "$WORK/d2/keep.txt" 2>/dev/null)" == "keep me" ]] || { echo "  FAIL  snapraid fix rebuilt the files of d2"; FAILED=1; sed 's/^/        /' "$WORK/out.txt"; }
expect_exit 0 "snapraid sync after the replace" -- "$BP" snapraid sync --force
expect_exit 1 "snapraid destroy needs --yes without a terminal" -- "$BP" snapraid destroy
expect_exit 0 "snapraid destroy" -- "$BP" --yes snapraid destroy
[[ -e /etc/snapraid.conf || -e "$WORK/p1/snapraid.parity" ]] && { echo "  FAIL  snapraid config and parity removed"; FAILED=1; }
expect_exit 1 "snapraid init refuses a path that isn't a mount point" -- "$BP" snapraid init --data "$WORK" --parity "$WORK/p1"
expect_exit 0 "snapraid init" -- "$BP" snapraid init --data "$WORK/d1" "$WORK/d2" --parity "$WORK/p1"
grep -q "^parity $WORK/p1/snapraid.parity" /etc/snapraid.conf || { echo "  FAIL  snapraid init wrote the parity line"; FAILED=1; }
expect_exit 0 "snapraid init again: nothing to do" -- "$BP" snapraid init --data "$WORK/d1" "$WORK/d2" --parity "$WORK/p1"
expect_exit 0 "snapraid sync after init" -- "$BP" snapraid sync --force

say "bp mergerfs"
D4="$(loop d4)" D5="$(loop d5)"
for d in "$D4" "$D5"; do mkfs.xfs -q -f "$d"; done
mkdir -p "$WORK/d4" "$WORK/d5"; mount "$D4" "$WORK/d4"; mount "$D5" "$WORK/d5"
expect_exit 1 "mergerfs create refuses a branch of another pool" -- "$BP" mergerfs create "$WORK/pool2" "$WORK/d1" "$WORK/d4"
expect_exit 1 "mergerfs create refuses a path that isn't a mount point" -- "$BP" mergerfs create "$WORK/pool2" "$WORK"
expect_exit 0 "mergerfs create (one branch)" -- "$BP" mergerfs create "$WORK/pool2" "$WORK/d4" --min-free 1M
findmnt -t fuse.mergerfs "$WORK/pool2" >/dev/null || { echo "  FAIL  pool2 mounted"; FAILED=1; }
grep -q "^$WORK/d4 $WORK/pool2 fuse.mergerfs .*category.create=mfs" /etc/fstab || { echo "  FAIL  fstab line for pool2"; FAILED=1; }
echo hello >"$WORK/pool2/hello"
[[ -f "$WORK/d4/hello" ]] || { echo "  FAIL  file written through the pool lands on the branch"; FAILED=1; }
"$BP" --json mergerfs create "$WORK/pool2" "$WORK/d4" | jq -e '.plan.changed == false' >/dev/null || { echo "  FAIL  mergerfs create again: nothing to do"; FAILED=1; }
expect_exit 0 "mergerfs branch add (live)" -- "$BP" mergerfs branch add pool2 "$WORK/d5"
getfattr -n user.mergerfs.branches --only-values "$WORK/pool2/.mergerfs" 2>/dev/null | grep -q "$WORK/d5" || { echo "  FAIL  mergerfs sees the added branch"; FAILED=1; }
grep -q "^$WORK/d4:$WORK/d5 $WORK/pool2 " /etc/fstab || { echo "  FAIL  fstab has the added branch"; FAILED=1; }
"$BP" --json mergerfs ls | jq -e "[.pools[] | select(.mount == \"$WORK/pool2\") | .branches[]] | length == 2" >/dev/null || { echo "  FAIL  mergerfs ls shows two branches"; FAILED=1; }
lscheck "ls: pool2 is a mergerfs array" "$(arr pool2) | .backends == [\"mergerfs\"]"
expect_exit 1 "mergerfs branch add refuses a pool not in fstab" -- "$BP" mergerfs branch add pool_mfs "$WORK/d5"
expect_exit 0 "mergerfs branch remove" -- "$BP" mergerfs branch remove pool2 "$WORK/d4"
[[ -e "$WORK/pool2/hello" ]] && { echo "  FAIL  removed branch's files left the pool view"; FAILED=1; }
expect_exit 1 "mergerfs branch remove refuses the last branch" -- "$BP" mergerfs branch remove pool2 "$WORK/d5"
D6="$(loopp d6)"
expect_exit 1 "mergerfs branch add of a bare disk needs --yes without a terminal" -- "$BP" mergerfs branch add pool2 "$D6" --mount "$WORK/d6"
expect_exit 0 "mergerfs branch add of a bare disk (format ext4, mount, add)" -- "$BP" --yes mergerfs branch add pool2 "$D6" --fs ext4 --mount "$WORK/d6"
findmnt -n -o FSTYPE "$WORK/d6" | grep -q ext4 || { echo "  FAIL  bare disk formatted ext4 and mounted"; FAILED=1; }
grep -q " $WORK/d6 ext4 defaults,nofail 0 2" /etc/fstab || { echo "  FAIL  fstab line by UUID for the formatted disk"; FAILED=1; }
tune2fs -l "${D6}p1" | grep -qE "^Reserved block count: +0$" || { echo "  FAIL  ext4 branch made with -m 0"; FAILED=1; }
getfattr -n user.mergerfs.branches --only-values "$WORK/pool2/.mergerfs" 2>/dev/null | grep -q "$WORK/d6" || { echo "  FAIL  mergerfs sees the formatted branch"; FAILED=1; }
expect_exit 0 "bare bp mergerfs: list and commands" -- "$BP" mergerfs
grep -q "bp mergerfs branch" "$WORK/out.txt" || { echo "  FAIL  bare bp mergerfs shows its commands"; FAILED=1; }
expect_exit 1 "mergerfs destroy needs --yes without a terminal" -- "$BP" mergerfs destroy pool2
expect_exit 0 "mergerfs destroy" -- "$BP" --yes mergerfs destroy pool2
findmnt "$WORK/pool2" >/dev/null && { echo "  FAIL  destroyed pool still mounted"; FAILED=1; }
grep -q " $WORK/pool2 " /etc/fstab && { echo "  FAIL  fstab still has the destroyed pool"; FAILED=1; }
[[ -f "$WORK/d4/hello" ]] || { echo "  FAIL  files stay on the branch after destroy"; FAILED=1; }

say "bp disk format"
DF="$(loopp df)"
expect_exit 1 "disk format refuses an unknown filesystem" -- "$BP" --yes disk format "$DF" --fs zfs
expect_exit 1 "disk format needs --yes without a terminal" -- "$BP" disk format "$DF" --mount "$WORK/fmt"
expect_exit 0 "disk format (xfs, mounted)" -- "$BP" --yes disk format "$DF" --mount "$WORK/fmt"
findmnt -n -o FSTYPE "$WORK/fmt" | grep -q xfs || { echo "  FAIL  formatted xfs and mounted"; FAILED=1; }
grep -q "^UUID=.* $WORK/fmt xfs defaults,nofail 0 2" /etc/fstab || { echo "  FAIL  fstab line for the formatted disk"; FAILED=1; }
expect_exit 1 "disk format refuses a mounted disk" -- "$BP" --yes disk format "$DF"

say "bp bench and bp disk burn-in"
expect_exit 0 "bench a mounted volume" -- "$BP" bench "$WORK/fmt" --quick --runtime 1 --size 32M
grep -q "random read 4K, QD32" "$WORK/out.txt" || { echo "  FAIL  bench prints the table"; FAILED=1; cat "$WORK/out.txt"; }
[[ -e "$WORK/fmt/.bp-bench.tmp" ]] && { echo "  FAIL  bench removes its test file"; FAILED=1; }
"$BP" --json bench "$WORK/fmt" --runtime 1 --size 32M --tests randread,write --compare \
  | jq -e '.kind == "bench" and (.results | length == 2) and (.compare | length == 4)' >/dev/null \
  || { echo "  FAIL  bench --json --compare"; FAILED=1; }
expect_exit 1 "bench refuses write tests on a disk in use" -- "$BP" --yes bench "$DF" --runtime 1
expect_exit 0 "bench reads a disk in use" -- "$BP" bench "$DF" --tests read --runtime 1 --size 16M
umount "$WORK/fmt"
BI="$(loop bi 32M)"
expect_exit 3 "burn-in needs --yes without a terminal" -- "$BP" disk burn-in "$BI"
expect_exit 3 "burn-in refuses an array member" -- "$BP" --yes disk burn-in "$D1"
BP_POLL_SECS=1 expect_exit 0 "burn-in a loop (badblocks only: no SMART)" -- "$BP" --yes disk burn-in "$BI"
grep -q "passed" "$WORK/out.txt" || { echo "  FAIL  burn-in passed"; FAILED=1; }

say "bp disk mount: the filesystem a disk has, kept"
sed -i "\| $WORK/fmt |d" /etc/fstab
mount "${DF}p1" "$WORK/fmt" && touch "$WORK/fmt/kept" && umount "$WORK/fmt"
expect_exit 0 "disk mount (a disk with one xfs partition)" -- "$BP" disk mount "$DF" "$WORK/mnt2"
[[ -e "$WORK/mnt2/kept" ]] || { echo "  FAIL  disk mount keeps the files"; FAILED=1; }
grep -q "^UUID=.* $WORK/mnt2 xfs defaults,nofail 0 2" /etc/fstab || { echo "  FAIL  fstab line for the mounted disk"; FAILED=1; }
expect_exit 1 "disk mount refuses a mounted disk" -- "$BP" disk mount "$DF" "$WORK/mnt3"
grep -q "already mounted at $WORK/mnt2" "$WORK/out.txt" || { echo "  FAIL  disk mount says where it is mounted"; FAILED=1; }
umount "$WORK/mnt2"; sed -i "\| $WORK/mnt2 |d" /etc/fstab

say "bp disk wipe"
truncate -s 600M "$WORK/w.img"
WL="$(losetup -fP --show "$WORK/w.img")"; LOOPS+=("$WL")
printf 'label: gpt\nsize=200M\n,\n' | sfdisk -q "$WL"
partx -u "$WL" 2>/dev/null; udevadm settle
mkfs.ext4 -q "${WL}p1"; mkfs.xfs -q -f "${WL}p2"
mkdir -p "$WORK/wt"; mount "${WL}p1" "$WORK/wt"
echo "UUID=$(blkid -s UUID -o value "${WL}p1") $WORK/wt ext4 defaults,nofail 0 0" >>/etc/fstab
# (Loop devices aren't listed as disks, so the picker hint is checked in the VM test plan.)
expect_exit 1 "disk wipe refuses a mounted disk without --unmount" -- "$BP" --yes disk wipe "$WL"
expect_exit 1 "disk wipe needs --yes without a terminal" -- "$BP" disk wipe "$WL" --unmount
expect_exit 0 "disk wipe --unmount" -- "$BP" --yes disk wipe "$WL" --unmount
findmnt "$WORK/wt" >/dev/null && { echo "  FAIL  wiped disk unmounted"; FAILED=1; }
grep -q " $WORK/wt " /etc/fstab && { echo "  FAIL  fstab line of the wiped disk removed"; FAILED=1; }
[[ -z "$(wipefs -n "$WL")" ]] || { echo "  FAIL  no signatures left: $(wipefs -n "$WL")"; FAILED=1; }
"$BP" --json disk wipe "$WL" | jq -e '.plan.changed == false' >/dev/null || { echo "  FAIL  wipe again: nothing to do"; FAILED=1; }
expect_exit 1 "disk wipe refuses an array member" -- "$BP" --yes disk wipe "$D1"

if ((FAILED)); then say "FAILED"; exit 1; fi
say "all checks passed"
