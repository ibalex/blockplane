#!/usr/bin/env bash
# shellcheck disable=SC2317,SC2329,SC2016  # helpers run through run/is and the trap; jq $vars
# The life cycle of every storage type, driven through bp itself: create, mount,
# move, snapshot and roll back where the backend has them, destroy. Plus one test
# for each bug found by hand while testing `bp configure`, so they stay fixed, and
# a few checks through the configure screen (needs python3-pyte).
#
#   sudo BP_INTEGRATION=1 BP=target/debug/bp tests/lifecycle.sh
#   scripts/vm.sh test lifecycle          the same in the test VM
#
# Runs only on a GitHub-hosted runner or a QEMU VM (it builds and destroys arrays
# on loop devices, edits /etc/fstab, /etc/snapraid.conf and /etc/blockplane, and
# writes systemd units; all put back at the end). Needs root and: zfsutils-linux,
# mdadm, lvm2, btrfs-progs, xfsprogs, mergerfs, snapraid, jq. The job checks need
# systemd running. Names start with bptest; mounts go under /mnt/bptest.

set -euo pipefail

[[ "${BP_INTEGRATION:-}" == 1 ]] || { echo "set BP_INTEGRATION=1 to run (it changes this machine)" >&2; exit 2; }
[[ $EUID -eq 0 ]] || { echo "run as root" >&2; exit 2; }
vendor="$(cat /sys/class/dmi/id/sys_vendor 2>/dev/null || true)"
if [[ "${GITHUB_ACTIONS:-}" != true || "${RUNNER_ENVIRONMENT:-}" != github-hosted ]] && [[ "$vendor" != QEMU ]]; then
  echo "refusing: $(hostname) is neither a GitHub-hosted runner nor a QEMU VM" >&2
  exit 2
fi
BP="$(readlink -f "${BP:-$(command -v bp)}")"
[[ -x "$BP" ]] || { echo "bp not found; set BP=path/to/bp" >&2; exit 2; }
HERE="$(cd "$(dirname "$0")" && pwd)"

WORK="$(mktemp -d /var/tmp/bptest-life.XXXXXX)"
M=/mnt/bptest
FAILED=0
SYSTEMD=0
[[ -d /run/systemd/system ]] && SYSTEMD=1
START=$SECONDS

say() { echo "==> $*" >&2; }
pass() { echo "  ok    $*"; }
fail() { echo "  FAIL  $*"; FAILED=1; }

# Kept aside while the test runs, put back after.
SAVED=(/etc/fstab /etc/snapraid.conf /etc/mdadm/mdadm.conf /etc/mdadm.conf /etc/blockplane)
save_files() {
  local f
  for f in "${SAVED[@]}"; do
    if [[ -e "$f" ]]; then
      mkdir -p "$WORK/saved$(dirname "$f")"
      cp -a "$f" "$WORK/saved$f"
    fi
  done
  rm -rf /etc/blockplane
}
restore_files() {
  local f
  for f in "${SAVED[@]}"; do
    rm -rf "$f"
    [[ -e "$WORK/saved$f" ]] && cp -a "$WORK/saved$f" "$f"
  done
  return 0
}

cleanup() {
  set +e
  if compgen -G "/etc/systemd/system/blockplane-bptest*" >/dev/null; then
    local u
    for u in /etc/systemd/system/blockplane-bptest*.timer; do systemctl disable --now "$(basename "$u")" 2>/dev/null; done
    systemctl stop 'blockplane-bptest*.service' 2>/dev/null
    rm -f /etc/systemd/system/blockplane-bptest*
    systemctl daemon-reload
  fi
  # Deepest mounts first.
  findmnt -rn -o TARGET | grep "^$M" | sort -r | while read -r t; do umount -l "$t"; done
  zpool destroy -f bptest_z 2>/dev/null
  vgremove -f bptest_v >/dev/null 2>&1
  local md
  for md in /dev/md/bptest*; do [[ -e "$md" ]] && mdadm --stop "$md" >/dev/null 2>&1; done
  local l
  for l in $(losetup -nO NAME,BACK-FILE | awk -v w="$WORK/" 'index($2, w) == 1 { print $1 }'); do
    wipefs -aq "$l" 2>/dev/null
    losetup -d "$l"
  done
  restore_files
  rm -rf "$M" "$WORK"
  echo "  (took $((SECONDS - START)) s)"
}

# loop NAME [SIZE]: a loop device (with partition scanning, for bp disk format).
loop() {
  truncate -s "${2:-512M}" "$WORK/$1.img"
  local l
  l="$(losetup -fP --show "$WORK/$1.img")"
  echo "$l"
}

# run DESC -- COMMAND...: it must work (bp commands get --yes --no-input).
run() {
  local what="$1" got=0
  shift 2
  "$@" >"$WORK/out.txt" 2>&1 || got=$?
  if [[ $got == 0 ]]; then
    pass "$what"
  else
    fail "$what   (exit $got)"
    sed 's/^/        /' "$WORK/out.txt" | tail -25
  fi
  return 0
}
# refused DESC -- COMMAND...: it must fail, and change nothing.
refused() {
  local what="$1" got=0
  shift 2
  "$@" >"$WORK/out.txt" 2>&1 || got=$?
  if [[ $got != 0 ]]; then pass "$what"; else fail "$what   (it ran)"; sed 's/^/        /' "$WORK/out.txt" | tail -10; fi
  return 0
}
# is DESC COMMAND...: a test that must hold.
is() {
  local what="$1"
  shift
  if "$@" >/dev/null 2>&1; then pass "$what"; else fail "$what"; fi
  return 0
}
bp() { "$BP" --yes --no-input "$@"; }
mounted() { findmnt -rn "$1" >/dev/null; }
not_mounted() { ! findmnt -rn "$1" >/dev/null; }
# lines_in_fstab PATTERN: how many lines (live or commented out by bp) match.
lines_in_fstab() { grep -c -- "$1" /etc/fstab || true; }
one_fstab_line() { [[ "$(lines_in_fstab "$1")" == 1 ]]; }
no_fstab_line() { [[ "$(lines_in_fstab "$1")" == 0 ]]; }
lsjson() { "$BP" ls --json >"$WORK/ls.json"; jq -e "$1" "$WORK/ls.json"; }
snaps() { "$BP" snapshot ls --json "$1" "$2" | jq -r "$3"; }

# BP_LIFE_ONLY="btrfs mergerfs": run only those parts (while working on one).
part() { [[ -z "${BP_LIFE_ONLY:-}" || " $BP_LIFE_ONLY " == *" $1 "* ]]; }

trap cleanup EXIT
save_files
mkdir -p "$M"
modprobe zfs 2>/dev/null || true

##############################################################################
if part btrfs; then
say "Btrfs RAID 1 on two loops: subvolume, snapshots, rollback both ways, mounts"
B1="$(loop b1 1G)" B2="$(loop b2 1G)"
run "btrfs create raid1" -- bp btrfs create -L bptest_b "$B1" "$B2" --mount "$M/b"
run "subvolume create, mounted" -- bp btrfs subvolume create bptest_b vol1 --mount "$M/vol1"
is "vol1 mounted" mounted "$M/vol1"
echo one >"$M/vol1/one" || fail "write $M/vol1/one"
run "snapshot" -- bp snapshot create btrfs "$M/vol1" --label first
S1="$(snaps btrfs "$M/vol1" '.snapshots[0].name')"
is "newest snapshot is the base" test "$(snaps btrfs "$M/vol1" '[.snapshots[] | select(.base)][0].name')" == "$S1"

# Rollback, yes path: the current data is saved as a snapshot first.
echo two >"$M/vol1/two" || fail "write $M/vol1/two"
run "rollback, keeping the current data" -- bp snapshot rollback btrfs "$M/vol1@$S1"
is "rolled back (two gone, one there)" test -e "$M/vol1/one" -a ! -e "$M/vol1/two"
is "current data saved as a pre-rollback snapshot" test "$(snaps btrfs "$M/vol1" '[.snapshots[] | select(.label == "pre-rollback")] | length')" == 1
is "the base is the snapshot rolled back to" test "$(snaps btrfs "$M/vol1" '[.snapshots[] | select(.base)][0].name')" == "$S1"
is "no hidden .pre-rollback subvolume left" bash -c "! btrfs subvolume list -a '$M/b' | grep -q '\.pre-rollback'"
is "still mounted after the rollback" mounted "$M/vol1"
# Rollback, no path: --discard-current.
echo three >"$M/vol1/three" || fail "write $M/vol1/three"
run "rollback, discarding the current data" -- bp snapshot rollback btrfs "$M/vol1@$S1" --discard-current
is "rolled back (three gone)" test ! -e "$M/vol1/three"
is "no second pre-rollback snapshot" test "$(snaps btrfs "$M/vol1" '[.snapshots[] | select(.label == "pre-rollback")] | length')" == 1

# Unmount / mount / move, one fstab line all along.
run "volume unmount" -- bp volume unmount "$M/vol1"
is "unmounted" not_mounted "$M/vol1"
is "its fstab line is parked, not removed" grep -q "^#bp-unmounted .*$M/vol1 " /etc/fstab
is "bp ls still lists vol1" lsjson '[.arrays[] | select(.name == "bptest_b") | .volumes[] | select(.name == "vol1")] | length == 1'
run "volume mount" -- bp volume mount "$M/vol1"
is "mounted again" mounted "$M/vol1"
is "one fstab line for vol1" one_fstab_line "subvol=/*vol1[, ]"
run "move to vol1b" -- bp volume move "$M/vol1" "$M/vol1b"
is "mounted at vol1b, not vol1" bash -c "findmnt -rn '$M/vol1b' >/dev/null && ! findmnt -rn '$M/vol1' >/dev/null"
is "files moved along" test -e "$M/vol1b/one"
run "move back" -- bp volume move "$M/vol1b" "$M/vol1"
is "still one fstab line for vol1" one_fstab_line "subvol=/*vol1[, ]"
run "unmount, then mount elsewhere" -- bash -c "'$BP' --yes --no-input volume unmount '$M/vol1' && '$BP' --yes --no-input volume mount '$M/vol1' --at '$M/vol1c'"
is "mounted at vol1c" mounted "$M/vol1c"
run "and back where it was" -- bp volume move "$M/vol1c" "$M/vol1"
is "one fstab line after it all" one_fstab_line "subvol=/*vol1[, ]"
refused "move onto a system path" -- bp volume move "$M/vol1" /usr/bptest
refused "move onto a folder that isn't empty" -- bash -c "mkdir -p '$M/full' && touch '$M/full/x' && '$BP' --yes --no-input volume move '$M/vol1' '$M/full'"

# A job on the volume follows it when it moves.
run "snapshot job on vol1" -- bp schedule add bptest-snap-vol1 --task snapshot --backend btrfs --target "$M/vol1" --when daily --keep-daily 3
run "move vol1 with a job on it" -- bp volume move "$M/vol1" "$M/vol1d"
is "the job's target moved too" jq -e --arg t "$M/vol1d" '.schedules[] | select(.id == "bptest-snap-vol1") | .target == $t' /etc/blockplane/config.json
run "move back" -- bp volume move "$M/vol1d" "$M/vol1"
run "remove the job" -- bp schedule rm bptest-snap-vol1

# Delete a subvolume that is mounted and holds snapshots and a nested subvolume
# (it failed with "Could not destroy subvolume/snapshot: Directory not empty").
run "a nested subvolume inside vol1" -- btrfs subvolume create "$M/vol1/inner"
run "subvolume delete (mounted, with .snapshots and inner)" -- bp btrfs subvolume delete bptest_b vol1
is "unmounted" not_mounted "$M/vol1"
is "no fstab line left for vol1" no_fstab_line "subvol=/*vol1[, ]"
is "vol1 and everything in it gone" bash -c "! btrfs subvolume list -a '$M/b' | grep -q vol1"
run "btrfs destroy (mounted)" -- bp btrfs destroy bptest_b -r
is "top level unmounted" not_mounted "$M/b"
is "devices free (no signature)" bash -c "[ -z \"\$(blkid -p -o value -s TYPE '$B1')\" ]"
fi

##############################################################################
if part zfs; then
say "ZFS raidz1 on three loops: dataset, zvol, snapshots, rollback past newer, move"
if command -v zpool >/dev/null; then
  Z1="$(loop z1)" Z2="$(loop z2)" Z3="$(loop z3)"
  run "pool create" -- bp zfs pool create bptest_z raidz1 "$Z1" "$Z2" "$Z3" -m "$M/z"
  run "dataset create" -- bp zfs dataset create bptest_z/ds -m "$M/ds"
  echo a >"$M/ds/a" || fail "write $M/ds/a"
  run "snapshot a" -- bp snapshot create zfs bptest_z/ds --label a
  sleep 1
  echo b >"$M/ds/b" || fail "write $M/ds/b"
  run "snapshot b" -- bp snapshot create zfs bptest_z/ds --label b
  SA="$(snaps zfs bptest_z/ds '.snapshots[] | select(.label == "a") | .name')"
  is "the newest (b) is the base" test "$(snaps zfs bptest_z/ds '[.snapshots[] | select(.base)][0].label')" == b
  refused "rollback past a newer snapshot needs --destroy-newer" -- bp snapshot rollback zfs "bptest_z/ds@$SA"
  run "rollback past it with --destroy-newer" -- bp snapshot rollback zfs "bptest_z/ds@$SA" --destroy-newer
  is "b gone, a there" test -e "$M/ds/a" -a ! -e "$M/ds/b"
  is "one snapshot left" test "$(snaps zfs bptest_z/ds '.snapshots | length')" == 1
  run "move the dataset" -- bp volume move "$M/ds" "$M/ds2"
  is "mountpoint property follows" test "$(zfs get -H -o value mountpoint bptest_z/ds)" == "$M/ds2"
  is "files there" test -e "$M/ds2/a"
  run "move back" -- bp volume move "$M/ds2" "$M/ds"
  run "zvol create" -- bp zfs volume create bptest_z/vol --size 64M
  run "zvol resize" -- bp zfs volume resize bptest_z/vol 96M
  is "zvol is 96M" test "$(zfs get -Hp -o value volsize bptest_z/vol)" == $((96 << 20))
  run "zvol destroy" -- bp zfs volume destroy bptest_z/vol -r
  run "dataset destroy with its snapshots" -- bp zfs dataset destroy bptest_z/ds -r
  is "dataset gone" bash -c "! zfs list bptest_z/ds"
  run "pool destroy" -- bp zfs pool destroy bptest_z
  is "pool gone" bash -c "! zpool list bptest_z"
else
  fail "zpool not installed"
fi
fi

##############################################################################
if part md; then
say "mdadm RAID 1 with Btrfs on top: destroy the whole stack while mounted"
if command -v mdadm >/dev/null; then
  R1="$(loop r1)" R2="$(loop r2)"
  run "mdadm create raid1" -- bp mdadm create bptest_m --level 1 "$R1" "$R2"
  udevadm settle
  run "btrfs on the md array" -- bp btrfs create /dev/md/bptest_m -L bptest_mb --mount "$M/mb"
  run "a subvolume on it, mounted" -- bp btrfs subvolume create bptest_mb data --mount "$M/mbdata"
  run "move the subvolume" -- bp volume move "$M/mbdata" "$M/mbdata2"
  is "one fstab line for data" one_fstab_line "subvol=/*data[, ]"
  run "mdadm destroy -r (mounted)" -- bp mdadm destroy bptest_m -r
  is "both unmounted" bash -c "! findmnt -rn '$M/mb' && ! findmnt -rn '$M/mbdata2'"
  is "no fstab lines left" no_fstab_line "$M/mb"
  is "array gone" test ! -e /dev/md/bptest_m
else
  fail "mdadm not installed"
fi
fi

##############################################################################
if part lvm; then
say "LVM on one loop: an LV with a filesystem, moved, unmounted, removed mounted"
V1="$(loop v1 600M)"
run "vg create" -- bp lvm vg create bptest_v "$V1"
run "lv create, ext4, mounted" -- bp lvm lv create bptest_v data --size 200M --fs ext4 --mount "$M/lv"
echo x >"$M/lv/x" || fail "write $M/lv/x"
run "move it" -- bp volume move "$M/lv" "$M/lv2"
is "files moved along" test -e "$M/lv2/x"
run "unmount" -- bp volume unmount "$M/lv2"
is "unmounted" not_mounted "$M/lv2"
run "mount" -- bp volume mount "$M/lv2"
is "one fstab line" one_fstab_line "$M/lv2 "
run "lv remove while mounted" -- bp lvm lv remove bptest_v/data
is "unmounted and its fstab line gone" bash -c "! findmnt -rn '$M/lv2' && ! grep -q '$M/lv2 ' /etc/fstab"
run "vg destroy" -- bp lvm vg destroy bptest_v
is "vg gone" bash -c "! vgs bptest_v"
fi

##############################################################################
say "mergerfs + SnapRAID on small disks"
# XFS needs 300M at least; still far below mergerfs's own 4G reserve.
D1="$(loop d1 512M)" D2="$(loop d2 512M)" P1="$(loop p1 600M)"
run "format and mount the disks" -- bash -c "for x in '$D1:d1' '$D2:d2' '$P1:p1'; do '$BP' --yes --no-input disk format \"\${x%%:*}\" --mount '$M/'\"\${x##*:}\" || exit 1; done"
run "mergerfs create" -- bp mergerfs create "$M/pool" "$M/d1" "$M/d2"
# The 4G default reserve refused every file on small disks.
run "a file can be written to a pool of small disks" -- dd if=/dev/urandom of="$M/pool/f1" bs=1M count=8 status=none
POOL="$(jq -r --arg m "$M/pool" '.arrays[] | select(any(.volumes[]; .mountpoint == $m)) | .name' <("$BP" ls --json))"
is "the pool is an array in bp ls ($POOL)" test -n "$POOL"
run "snapraid init" -- bp snapraid init --data "$M/d1" "$M/d2" --parity "$M/p1" --content "$M/d1/.snapraid.content" "$M/d2/.snapraid.content"
rm -f "$M/pool/f1"
# The first sync of an empty array used to say "nothing to do".
if [[ $SYSTEMD == 1 ]]; then
  # A check that finds something is not a failed job.
  run "check job on the array" -- bp schedule add bptest-chk --task check --target "$POOL" --when daily
  run "schedule apply" -- bp schedule apply
  got=0
  "$BP" --no-input schedule run bptest-chk >"$WORK/out.txt" 2>&1 || got=$?
  # bp check's own code (1 = warnings), and it says the job ran, not that it failed.
  is "schedule run passes on the check's exit code 1 (got $got)" test "$got" == 1
  is "and says the job ran and found warnings" grep -q "ran and found warnings" "$WORK/out.txt"
  is "its result reads found warnings" bash -c "'$BP' schedule ls --json | jq -e '.schedules[] | select(.id == \"bptest-chk\") | .result == \"found warnings\"'"
fi
run "first sync on the empty array" -- bp snapraid sync
is "content file written" test -s "$M/d1/.snapraid.content"
run "pool unmount" -- bp volume unmount "$M/pool"
is "unmounted" not_mounted "$M/pool"
is "the unmounted pool is still listed" lsjson '[.arrays[] | select(.name == "'"$POOL"'")] | length == 1'
run "pool mount" -- bp volume mount "$M/pool"
is "mounted again" mounted "$M/pool"
run "move the pool" -- bp volume move "$M/pool" "$M/pool2"
is "same array name after the move (jobs keep their history)" lsjson '[.arrays[] | select(.name == "'"$POOL"'")] | length == 1'
is "bp check by that name works" "$BP" check "$POOL"
run "move back" -- bp volume move "$M/pool2" "$M/pool"
is "one fstab line for the pool" one_fstab_line "fsname=mergerfs-"

##############################################################################
if [[ $SYSTEMD == 1 ]]; then
  say "jobs under systemd: Run Now without waiting, running state, output"
  dd if=/dev/urandom of="$M/d1/big" bs=1M count=200 status=none || fail "write $M/d1/big"
  run "sync job" -- bp schedule add bptest-sync --task snapraid-sync --when weekly
  run "schedule apply" -- bp schedule apply
  run "run --no-wait returns at once" -- timeout 10 "$BP" --yes --no-input schedule run bptest-sync --no-wait
  seen=0
  for _ in $(seq 120); do
    st="$("$BP" schedule ls --json | jq -c '.schedules[] | select(.id == "bptest-sync") | {running, progress, result}')"
    if jq -e '.running != null' <<<"$st" >/dev/null; then seen=1; fi
    jq -e '.running == null and .result != null' <<<"$st" >/dev/null && break
    sleep 1
  done
  echo "        last state: $st (seen running: $seen)"
  is "the job ended with success" jq -e '.result == "success"' <<<"$st"
  is "bp schedule log shows its output and the result" bash -c "'$BP' schedule log bptest-sync | tail -1 | grep -q 'done: bptest-sync ok'"
  is "its LAST is set" bash -c "'$BP' schedule ls --json | jq -e '.schedules[] | select(.id == \"bptest-sync\") | .last != null'"
fi

##############################################################################
if python3 -c 'import pyte' 2>/dev/null; then
  say "bp configure screen"
  python3 "$HERE/configure-drive.py" "$BP" "$POOL" "$SYSTEMD" || FAILED=1
else
  echo "  skip  configure screen (python3-pyte not installed)"
fi

##############################################################################
say "tear down through bp: jobs, snapraid, pool, wipe a mounted disk"
if [[ $SYSTEMD == 1 ]]; then
  run "remove the jobs" -- bash -c "'$BP' --yes --no-input schedule rm bptest-chk && '$BP' --yes --no-input schedule rm bptest-sync"
  is "their timers are gone" bash -c "! compgen -G '/etc/systemd/system/blockplane-bptest*'"
fi
run "snapraid destroy" -- bp snapraid destroy
run "mergerfs destroy" -- bp mergerfs destroy "$M/pool"
is "pool unmounted, no fstab line" bash -c "! findmnt -rn '$M/pool' && ! grep -q fsname=mergerfs- /etc/fstab"
run "wipe a mounted data disk (--unmount)" -- bp disk wipe "$D1" --unmount
is "unmounted, no fstab line, no partitions" bash -c "! findmnt -rn '$M/d1' && ! grep -q '$M/d1 ' /etc/fstab && [ -z \"\$(lsblk -nro NAME '$D1' | tail -n +2)\" ]"

echo
if [[ $FAILED == 0 ]]; then say "all life-cycle checks passed"; else say "SOME CHECKS FAILED"; fi
exit "$FAILED"
