#!/usr/bin/env bash
# A QEMU test VM for blockplane, with its own kernel, the storage tools and a dozen
# spare virtual disks, so nothing touches this machine's disks.
#
#   vm.sh test create      # image, boot, ZFS (DKMS) + mdadm, LVM, Btrfs, LUKS, mergerfs,
#                          # SnapRAID, smartmontools, Rust; then saves the clean snapshot
#   vm.sh test check       # copy this checkout in; cargo test, build bp, real-storage tests
#   vm.sh test lifecycle   # copy this checkout in, build bp, then every storage type's life
#                          # cycle and the bugs found by hand (tests/lifecycle.sh, loop devices)
#   vm.sh test install     # copy this checkout in, build bp, install it as /usr/local/bin/bp
#   vm.sh test populate    # sample arrays of every kind on bpdisk1..12 (bpdisk13 stays free)
#   vm.sh test degrade     # fail one disk of the md array
#   vm.sh test reset       # back to the clean snapshot: right after create, no arrays
#   vm.sh test start | stop | status | ssh [COMMAND...] | log [serial] | destroy
#
# Runs as your normal user, no root and no libvirt. Needs on this machine:
#   qemu-system-x86_64 and qemu-img     (Debian/Ubuntu: apt install qemu-system-x86 qemu-utils)
#   cloud-localds, or genisoimage/xorriso   (apt install cloud-image-utils)
#   curl, ssh, tar, git, and an SSH key (~/.ssh/id_ed25519.pub or set BP_VM_PUBKEY)
#   /dev/kvm usable by you (group kvm); without it QEMU emulates, very slowly.
#
# Settings, from the environment or ${XDG_CONFIG_HOME:-~/.config}/blockplane/vm.env
# (lines like BP_VM_DIR=/tank/vms). `create` saves them with the VM, so later commands
# use the same ones.
#   BP_VM_DIR        where VMs and the downloaded image live (default ~/.cache/blockplane-vms)
#   BP_VM_SSH_PORT   SSH on 127.0.0.1 (default 2222)
#   BP_VM_MEM, BP_VM_CPUS, BP_VM_DISKS, BP_VM_DISK_SIZE
#                    MiB of RAM (4096), CPUs (2), spare disks (13), disk size (4G; sparse,
#                    so they use only what is written)
#   BP_VM_PUBKEY     SSH public key file for user bp in the VM
#   BP_VM_SRC        blockplane checkout to build (default: the one this script is in)
#   BP_VM_PROFILE    cargo profile `install` builds: fast (default; no optimisation,
#                    rebuilds in seconds) or release (what users get; slow to build)

# shellcheck disable=SC2054,SC2029,SC2016  # QEMU options use commas; vm_ssh and GUARD run in the VM
set -euo pipefail

usage() { sed -n '2,/^$/p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }

KIND="${1:-}"
CMD="${2:-}"
case "$KIND" in test) ;; *) usage ;; esac
[[ -n "$CMD" ]] || usage
shift 2

conf="${XDG_CONFIG_HOME:-$HOME/.config}/blockplane/vm.env"
# shellcheck source=/dev/null
[[ -f "$conf" ]] && source "$conf"

ROOT="${BP_VM_DIR:-$HOME/.cache/blockplane-vms}"
DIR="$ROOT/$KIND"
IMAGES="$ROOT/images"
NAME="bp-$KIND"
LOG="$DIR/vm.log"
IMAGE_URL="https://cloud.debian.org/images/cloud/trixie/latest"
IMAGE="debian-13-genericcloud-amd64.qcow2"
SNAPSHOT="clean"   # qcow2 snapshot of every disk right after create; `reset` restores it

# Settings: saved ones first (the VM was made with them), else environment, else defaults.
if [[ -f "$DIR/settings" ]]; then
  # shellcheck source=/dev/null
  source "$DIR/settings"
else
  SSH_PORT="${BP_VM_SSH_PORT:-2222}"
  MEM="${BP_VM_MEM:-4096}"
  CPUS="${BP_VM_CPUS:-2}"
  NDISKS="${BP_VM_DISKS:-13}"
  DISK_SIZE="${BP_VM_DISK_SIZE:-4G}"
fi

die() { echo "vm.sh $KIND: $*" >&2; [[ -d "$DIR" ]] && echo "$(date '+%F %T') ERROR $*" >>"$LOG"; exit 1; }
say() { echo "==> $*" >&2; [[ -d "$DIR" ]] && echo "$(date '+%F %T') $*" >>"$LOG"; return 0; }
STEP=0 STEPS=0
step() { STEP=$((STEP + 1)); say "[$STEP/$STEPS] $*"; }
need() { command -v "$1" >/dev/null || die "$1 not found. $2"; }

ssh_opts=(
  -o "UserKnownHostsFile=$DIR/known_hosts" -o StrictHostKeyChecking=accept-new
  -o BatchMode=yes -o ConnectTimeout=5 -o LogLevel=ERROR -p "$SSH_PORT"
)
# Every command over SSH first checks that it landed in a QEMU guest, so a port mix-up
# (say, this machine's own sshd on the same port) can never run pool or setup commands here.
GUARD='[ "$(cat /sys/class/dmi/id/sys_vendor 2>/dev/null)" = QEMU ] || { echo "vm.sh: refusing: $(hostname) is not a QEMU VM" >&2; exit 99; }'
vm_ssh() {
  if (($#)); then
    ssh "${ssh_opts[@]}" bp@127.0.0.1 "$GUARD; $*"
  else
    ssh "${ssh_opts[@]}" bp@127.0.0.1 "$GUARD" && ssh -t "${ssh_opts[@]}" bp@127.0.0.1
  fi
}

running() { [[ -f "$DIR/qemu.pid" ]] && kill -0 "$(cat "$DIR/qemu.pid")" 2>/dev/null; }
exists() { [[ -f "$DIR/vm.qcow2" ]]; }
need_vm() { exists || die "no VM yet; run: $0 $KIND create"; }
need_running() { running || die "not running; run: $0 $KIND start"; }
disk_files() { local i; for ((i = 1; i <= NDISKS; i++)); do echo "$DIR/disk$i.qcow2"; done; }

src_dir() {
  local s="${BP_VM_SRC:-}"
  [[ -n "$s" ]] || s="$(git -C "$(dirname "$(readlink -f "$0")")" rev-parse --show-toplevel 2>/dev/null)" \
    || die "not inside a blockplane git checkout; set BP_VM_SRC"
  grep -q '^name = "blockplane"' "$s/Cargo.toml" 2>/dev/null || die "$s is not a blockplane checkout"
  echo "$s"
}

pubkey() {
  if [[ -n "${BP_VM_PUBKEY:-}" ]]; then echo "$BP_VM_PUBKEY"; return; fi
  local key
  for key in "$HOME/.ssh/id_ed25519.pub" "$HOME/.ssh/id_ecdsa.pub" "$HOME/.ssh/id_rsa.pub"; do
    [[ -f "$key" ]] && { echo "$key"; return; }
  done
  die "no SSH public key in ~/.ssh; create one (ssh-keygen -t ed25519) or set BP_VM_PUBKEY"
}

save_settings() {
  {
    local v
    for v in SSH_PORT MEM CPUS NDISKS DISK_SIZE; do
      printf '%s=%q\n' "$v" "${!v}"
    done
  } >"$DIR/settings"
}

# --- building ------------------------------------------------------------------

download() {
  mkdir -p "$IMAGES"
  if [[ -f "$IMAGES/$IMAGE" ]]; then say "using the downloaded $IMAGE"; return; fi
  say "downloading $IMAGE"
  curl -fL --progress-bar -o "$IMAGES/$IMAGE.part" "$IMAGE_URL/$IMAGE"
  curl -fsSL -o "$IMAGES/SHA512SUMS" "$IMAGE_URL/SHA512SUMS"
  (cd "$IMAGES" && grep " $IMAGE\$" SHA512SUMS | sed "s/$IMAGE\$/$IMAGE.part/" | sha512sum -c --quiet) \
    || die "checksum mismatch for $IMAGE"
  mv "$IMAGES/$IMAGE.part" "$IMAGES/$IMAGE"
}

make_seed() {
  local key
  key="$(cat "$(pubkey)")"
  mkdir -p "$DIR/seed"
  cat >"$DIR/seed/meta-data" <<EOF
instance-id: $NAME
local-hostname: $NAME
EOF
  cat >"$DIR/seed/user-data" <<EOF
#cloud-config
users:
  - name: bp
    shell: /bin/bash
    sudo: "ALL=(ALL) NOPASSWD:ALL"
    ssh_authorized_keys:
      - $key
ssh_pwauth: false
# No automatic updates: Debian's apt-daily timers and unattended-upgrades would run apt
# in the background and hold the dpkg lock. bootcmd runs early on every boot.
bootcmd:
  - systemctl disable --now apt-daily.timer apt-daily-upgrade.timer || true
  - systemctl mask --now unattended-upgrades.service || true
write_files:
  - path: /etc/apt/apt.conf.d/99blockplane-no-auto-updates
    content: |
      APT::Periodic::Update-Package-Lists "0";
      APT::Periodic::Unattended-Upgrade "0";
package_update: true
packages: [smartmontools, mdadm, lvm2, btrfs-progs, xfsprogs, cryptsetup, mergerfs, attr, snapraid,
  gdisk, fio, jq, curl, git, cargo, rustc, python3-pyte]
runcmd:
  # ZFS is in contrib; zfs-dkms builds the module for the running kernel.
  - "sed -i 's/^Components: main\$/Components: main contrib/' /etc/apt/sources.list.d/debian.sources"
  - apt-get update -q
  - DEBIAN_FRONTEND=noninteractive apt-get install -y -q linux-headers-\$(uname -r) zfs-dkms zfsutils-linux
  - modprobe zfs
  - touch /var/lib/bp-vm-ready
EOF
  rm -f "$DIR/seed.iso"
  if command -v cloud-localds >/dev/null; then
    cloud-localds "$DIR/seed.iso" "$DIR/seed/user-data" "$DIR/seed/meta-data"
  elif command -v genisoimage >/dev/null; then
    genisoimage -quiet -output "$DIR/seed.iso" -volid cidata -joliet -rock \
      "$DIR/seed/user-data" "$DIR/seed/meta-data"
  elif command -v xorriso >/dev/null; then
    xorriso -as mkisofs -quiet -output "$DIR/seed.iso" -volid cidata -joliet -rock \
      "$DIR/seed/user-data" "$DIR/seed/meta-data"
  else
    die "need cloud-localds, genisoimage or xorriso (apt install cloud-image-utils)"
  fi
}

make_disks() {
  local size=16G
  qemu-img create -q -f qcow2 -b "$IMAGES/$IMAGE" -F qcow2 "$DIR/vm.qcow2" "$size"
  local f
  for f in $(disk_files); do qemu-img create -q -f qcow2 "$f" "$DISK_SIZE"; done
  say "$NDISKS spare disks of $DISK_SIZE (sparse), serials bpdisk1..bpdisk$NDISKS"
}

wait_ssh() {
  say "waiting for SSH on 127.0.0.1:$SSH_PORT"
  local i
  for ((i = 0; i < 300; i++)); do
    local rc=0
    vm_ssh true 2>/dev/null || rc=$?
    ((rc == 0)) && return
    ((rc == 99)) && die "127.0.0.1:$SSH_PORT is not this VM (not a QEMU guest); pick another BP_VM_SSH_PORT"
    running || die "QEMU exited; see $DIR/serial.log"
    sleep 2
  done
  die "no SSH after 10 minutes; see $DIR/serial.log"
}

wait_zfs() {
  say "cloud-init is installing ZFS and the storage tools (DKMS builds the module; a few minutes)"
  vm_ssh 'sudo cloud-init status --wait >/dev/null; test -f /var/lib/bp-vm-ready' \
    || die "provisioning failed; see: $0 $KIND ssh sudo cat /var/log/cloud-init-output.log"
  vm_ssh 'sudo modprobe zfs && sudo zfs version && cargo --version' | tee -a "$LOG" >&2
}

# Copy the checkout's files (tracked and untracked, not ignored) into the VM at $1,
# keeping the cargo build directory (target) there. $2 = "sudo" to write as root.
push_source() {
  local dest="$1" sudo="${2:-}" src f
  src="$(src_dir)"
  say "copying $src (commit $(git -C "$src" rev-parse --short HEAD 2>/dev/null || echo '?')) to $dest"
  local list
  list="$(mktemp)"
  while IFS= read -r -d '' f; do
    [[ -e "$src/$f" ]] && printf '%s\0' "$f"
  done < <(git -C "$src" ls-files -z -co --exclude-standard) >"$list"
  tar -C "$src" --null -T "$list" -czf - | vm_ssh "set -e; $sudo mkdir -p $dest;
    $sudo find $dest -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +;
    $sudo tar -xzf - -C $dest --no-same-owner"
  rm -f "$list"
}

# --- start / stop ----------------------------------------------------------------

cmd_start() {
  running && { say "already running (ssh port $SSH_PORT)"; return; }
  need_vm
  local accel=(-machine q35,accel=tcg -cpu max)
  if [[ -r /dev/kvm && -w /dev/kvm ]]; then
    accel=(-machine q35,accel=kvm -cpu host)
  else
    say "no usable /dev/kvm: emulating (slow). Add yourself to group kvm for speed."
  fi
  local fwd="hostfwd=tcp:127.0.0.1:$SSH_PORT-:22"
  local args=(
    -name "$NAME" "${accel[@]}" -smp "$CPUS" -m "$MEM"
    -display none -daemonize -pidfile "$DIR/qemu.pid" -serial "file:$DIR/serial.log"
    -drive "file=$DIR/vm.qcow2,if=none,id=root,format=qcow2" -device virtio-blk-pci,drive=root,bootindex=0
    -netdev "user,id=net0,$fwd" -device virtio-net-pci,netdev=net0
    -device virtio-rng-pci -device virtio-scsi-pci,id=scsi0
  )
  [[ -f "$DIR/seed.iso" ]] && args+=(-drive "file=$DIR/seed.iso,if=virtio,format=raw,readonly=on")
  local i=1 f
  for f in $(disk_files); do
    args+=(
      -drive "file=$f,if=none,id=d$i,format=qcow2"
      -device "scsi-hd,drive=d$i,bus=scsi0.0,serial=bpdisk$i,vendor=BLKPLANE,product=TESTDISK"
    )
    i=$((i + 1))
  done
  say "starting $NAME ($CPUS CPUs, $MEM MiB)"
  qemu-system-x86_64 "${args[@]}"
}

cmd_stop() {
  running || { say "not running"; return 0; }
  say "shutting down"
  vm_ssh 'sudo systemctl poweroff' 2>/dev/null || true
  local i
  for ((i = 0; i < 60; i++)); do running || { rm -f "$DIR/qemu.pid"; return 0; }; sleep 1; done
  say "still running after 60s; killing QEMU"
  kill "$(cat "$DIR/qemu.pid")" 2>/dev/null || true
  rm -f "$DIR/qemu.pid"
}

# --- test VM -------------------------------------------------------------------

# One array of each kind, made with the native tools (bp can't create arrays yet), with
# fstab/crypttab/mdadm.conf entries so they come back after a reboot.
cmd_populate() {
  need_running
  say "creating sample arrays on bpdisk1..12 (bpdisk13 stays free)"
  vm_ssh 'sudo bash -s' <<'EOF'
set -euo pipefail
dev() { lsblk -dnpo PATH,SERIAL | awk -v s="$1" '$2 == s { print $1 }'; }
byid() { local d; d="$(dev "$1")"; [ -n "$d" ] || { echo "no disk $1" >&2; exit 1; }
  for l in /dev/disk/by-id/scsi-*; do [ "$(readlink -f "$l")" = "$d" ] && case "$l" in *-part*) ;; *) echo "$l"; return;; esac; done
  echo "$d"; }
uuid() { blkid -s UUID -o value "$1"; }

if zpool list tank >/dev/null 2>&1 || [ -e /dev/md/data ]; then
  echo "sample arrays exist already; run: vm.sh test reset, then populate" >&2
  exit 1
fi
for i in $(seq 1 12); do wipefs -aq "$(dev bpdisk$i)"; done

# ZFS: raidz1 on bpdisk1-3, datasets, a zvol, an encrypted dataset
zpool create -f -o ashift=12 -O compression=lz4 -O atime=off \
  tank raidz1 "$(byid bpdisk1)" "$(byid bpdisk2)" "$(byid bpdisk3)"
zfs create tank/media
zfs create tank/home
zfs create -s -V 1G tank/vm-disk
echo 'testvm-passphrase' | zfs create -o encryption=on -o keyformat=passphrase -o keylocation=prompt tank/secure
head -c 64M /dev/urandom >/tank/media/sample.bin

# mdadm raid5 on bpdisk4-6, Btrfs with subvolumes on top
mdadm --create /dev/md/data --run --quiet --level=5 --raid-devices=3 \
  "$(byid bpdisk4)" "$(byid bpdisk5)" "$(byid bpdisk6)"
mdadm --detail --scan >>/etc/mdadm/mdadm.conf
mkfs.btrfs -q -f -L data /dev/md/data
mkdir -p /srv/data
mount /dev/md/data /srv/data
btrfs subvolume create /srv/data/@data >/dev/null
btrfs subvolume create /srv/data/@snapshots >/dev/null
umount /srv/data
echo "UUID=$(uuid /dev/md/data) /srv/data btrfs subvol=@data,nofail 0 0" >>/etc/fstab
echo "UUID=$(uuid /dev/md/data) /srv/data/.snapshots btrfs subvol=@snapshots,nofail 0 0" >>/etc/fstab
systemctl daemon-reload
mount /srv/data
mkdir -p /srv/data/.snapshots
mount /srv/data/.snapshots

# LVM on LUKS on bpdisk7 (key file, opened at boot through crypttab)
install -d -m 700 /etc/blockplane-test
head -c 64 /dev/urandom >/etc/blockplane-test/luks.key
chmod 600 /etc/blockplane-test/luks.key
cryptsetup luksFormat -q --type luks2 --key-file /etc/blockplane-test/luks.key "$(byid bpdisk7)"
echo "bpcrypt UUID=$(uuid "$(byid bpdisk7)") /etc/blockplane-test/luks.key luks,nofail" >>/etc/crypttab
cryptsetup open --key-file /etc/blockplane-test/luks.key "$(byid bpdisk7)" bpcrypt
pvcreate -q /dev/mapper/bpcrypt
vgcreate -q vgtest /dev/mapper/bpcrypt
lvcreate -q -y -L 1G -n data vgtest
lvcreate -q -y -L 256M -n swap vgtest
mkfs.ext4 -q /dev/vgtest/data
mkswap -q /dev/vgtest/swap
mkdir -p /srv/lv
echo "/dev/vgtest/data /srv/lv ext4 nofail 0 0" >>/etc/fstab
echo "/dev/vgtest/swap none swap nofail 0 0" >>/etc/fstab
systemctl daemon-reload
mount /srv/lv
swapon /dev/vgtest/swap

# Btrfs raid1 on bpdisk8-9
mkfs.btrfs -q -f -L backup -d raid1 -m raid1 "$(byid bpdisk8)" "$(byid bpdisk9)"
udevadm settle
mkdir -p /backup
echo "LABEL=backup /backup btrfs nofail 0 0" >>/etc/fstab
systemctl daemon-reload
mount /backup

# mergerfs over xfs on bpdisk10-11, SnapRAID parity on bpdisk12
for n in 10 11 12; do mkfs.xfs -q -f "$(byid bpdisk$n)"; done
udevadm settle
mkdir -p /mnt/disk1 /mnt/disk2 /mnt/parity1 /mnt/storage
echo "UUID=$(uuid "$(byid bpdisk10)") /mnt/disk1 xfs nofail 0 0" >>/etc/fstab
echo "UUID=$(uuid "$(byid bpdisk11)") /mnt/disk2 xfs nofail 0 0" >>/etc/fstab
echo "UUID=$(uuid "$(byid bpdisk12)") /mnt/parity1 xfs nofail 0 0" >>/etc/fstab
echo "/mnt/disk* /mnt/storage fuse.mergerfs category.create=mfs,allow_other,nofail 0 0" >>/etc/fstab
systemctl daemon-reload
mount /mnt/disk1
mount /mnt/disk2
mount /mnt/parity1
mount /mnt/storage
cat >/etc/snapraid.conf <<CONF
parity /mnt/parity1/snapraid.parity
content /var/snapraid.content
content /mnt/disk1/.snapraid.content
data d1 /mnt/disk1/
data d2 /mnt/disk2/
CONF
head -c 32M /dev/urandom >/mnt/storage/sample.bin
snapraid sync >/dev/null 2>&1 || echo "snapraid sync failed (not needed for bp ls)" >&2
update-initramfs -u >/dev/null 2>&1 || true
EOF
  say "done; see them with: $0 $KIND ssh bp ls   (after $0 $KIND install)"
}

cmd_degrade() {
  need_running
  say "failing bpdisk5 in md array data (mdadm /dev/md/data --remove, then --add, undoes it)"
  vm_ssh 'bash -s' <<'EOF'
set -euo pipefail
d5="$(lsblk -dnpo PATH,SERIAL | awk '$2 == "bpdisk5" { print $1 }')"
[ -e /dev/md/data ] || { echo "no md array data; run: vm.sh test populate" >&2; exit 1; }
sudo mdadm /dev/md/data --fail "$d5"
cat /proc/mdstat
EOF
}

take_snapshot() {
  say "saving snapshot '$SNAPSHOT' of every disk (for reset)"
  local f
  for f in "$DIR/vm.qcow2" $(disk_files); do
    qemu-img snapshot -d "$SNAPSHOT" "$f" 2>/dev/null || true
    qemu-img snapshot -c "$SNAPSHOT" "$f"
  done
}

cmd_reset() {
  need_vm
  cmd_stop
  say "restoring snapshot '$SNAPSHOT'"
  local f
  for f in "$DIR/vm.qcow2" $(disk_files); do qemu-img snapshot -a "$SNAPSHOT" "$f"; done
  cmd_start
  wait_ssh
  say "reset done"
}

# Copy the checkout in, build bp (profile $BP_VM_PROFILE, default fast), install it as
# /usr/local/bin/bp.
cmd_install() {
  need_running
  push_source blockplane
  local profile="${BP_VM_PROFILE:-fast}" out
  case "$profile" in
    release) out=release ;;
    dev) out=debug ;;
    *) out="$profile" ;;
  esac
  say "building bp (cargo build --profile $profile)"
  local commit
  commit="$(git -C "$(src_dir)" rev-parse --short HEAD 2>/dev/null)"
  if [[ -n "$(git -C "$(src_dir)" status --porcelain 2>/dev/null)" ]]; then
    commit+="+changes"
  fi
  vm_ssh "set -e; cd ~/blockplane && BP_COMMIT='$commit' cargo build --profile '$profile' --locked -q && sudo install -m 755 target/$out/bp /usr/local/bin/bp && bp --version" \
    2>&1 | tee -a "$LOG" >&2
}

# Runs what CI runs, inside the VM, against this checkout: unit tests, then the real
# storage tests (tests/integration.sh, arrays on loop devices, names start with bptest).
# Extra arguments go to cargo test (e.g. a test name).
cmd_check() {
  need_running
  STEPS=3
  step "copying the checkout and building bp"
  cmd_install
  local q="" a failed=()
  for a in "$@"; do q+=" $(printf '%q' "$a")"; done
  step "unit tests"
  vm_ssh "cd ~/blockplane && cargo test --locked -q$q" 2>&1 | tee -a "$LOG" || failed+=(unit)
  step "real-storage tests (as root, loop devices)"
  vm_ssh "cd ~/blockplane && sudo BP_INTEGRATION=1 BP=/usr/local/bin/bp tests/integration.sh" 2>&1 | tee -a "$LOG" \
    || failed+=(integration)
  if ((${#failed[@]})); then die "failed: ${failed[*]} (full output in $LOG)"; fi
  say "all passed"
}

# tests/lifecycle.sh in the VM: create, mount, move, snapshot, roll back and destroy
# every storage type through bp, the bugs found by hand, a few configure screen checks.
# Extra arguments pick parts (btrfs zfs md lvm); the mergerfs part always runs.
cmd_lifecycle() {
  need_running
  STEPS=2
  step "copying the checkout and building bp"
  cmd_install
  step "life-cycle tests (as root, loop devices)"
  local only="${*:-}"
  vm_ssh "command -v python3 >/dev/null && python3 -c 'import pyte' 2>/dev/null || sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -q python3-pyte >/dev/null; cd ~/blockplane && sudo BP_INTEGRATION=1 BP_LIFE_ONLY='$only' BP=/usr/local/bin/bp tests/lifecycle.sh" 2>&1 | tee -a "$LOG" \
    || die "life-cycle tests failed (full output in $LOG)"
  say "all passed"
}

print_test_next() {
  cat <<EOF

The test VM is ready, with no arrays: this is the clean snapshot that "$0 test reset"
returns to.

  $0 test check       # build bp from this checkout, run unit and real-storage tests
  $0 test install     # just build and install bp
  $0 test populate    # sample arrays of every kind (bpdisk13 stays free)
  $0 test ssh bp ls   # look at them
  $0 test reset       # wipe everything back to the clean snapshot

To reach it with plain ssh, add this to ~/.ssh/config:

  Host $NAME
    HostName 127.0.0.1
    Port $SSH_PORT
    User bp
    UserKnownHostsFile $DIR/known_hosts
EOF
}

create_test() {
  STEPS=6
  step "downloading the Debian 13 cloud image"; download
  step "writing the cloud-init seed"; make_seed
  step "creating the disks"; make_disks
  step "booting"; cmd_start; wait_ssh
  step "installing ZFS and the storage tools"; wait_zfs
  step "saving the clean snapshot"
  cmd_stop
  rm -f "$DIR/seed.iso"  # cloud-init is done; don't attach it again
  take_snapshot
  cmd_start; wait_ssh
  print_test_next
}

# --- common ----------------------------------------------------------------------

cmd_create() {
  need qemu-system-x86_64 "apt install qemu-system-x86"
  need qemu-img "apt install qemu-utils"
  need curl "apt install curl"
  need ssh "apt install openssh-client"
  need git "apt install git"
  exists && die "a VM already exists in $DIR; use start, or destroy it first"
  mkdir -p "$DIR"
  save_settings
  say "creating the $KIND VM in $DIR (log: $LOG)"
  create_test
}

cmd_status() {
  if running; then echo "$NAME: running (pid $(cat "$DIR/qemu.pid")), ssh bp@127.0.0.1 -p $SSH_PORT"
  elif exists; then echo "$NAME: stopped"
  else echo "$NAME: not created"; return 0; fi
  echo "files in $DIR"
  running || return 0
  vm_ssh 'if command -v bp >/dev/null; then bp ls; else lsblk; fi' 2>&1 || true
}

cmd_log() {
  [[ -d "$DIR" ]] || die "no VM yet"
  if [[ "${1:-}" == serial ]]; then tail -n 60 "$DIR/serial.log"; else tail -n 60 "$LOG"; fi
}

cmd_destroy() {
  [[ -d "$DIR" ]] || { say "nothing to delete"; return; }
  cmd_stop
  say "deleting $DIR (the downloaded image stays in $IMAGES)"
  rm -rf "$DIR"
}

case "$CMD" in
  create) cmd_create ;;
  start) cmd_start; wait_ssh ;;
  stop) cmd_stop ;;
  status) cmd_status ;;
  ssh) need_running; vm_ssh "$@" ;;
  log) cmd_log "$@" ;;
  destroy) cmd_destroy "$@" ;;
  populate) cmd_populate ;;
  degrade) cmd_degrade ;;
  reset) cmd_reset ;;
  install) cmd_install ;;
  check) cmd_check "$@" ;;
  lifecycle) cmd_lifecycle "$@" ;;
  *) usage ;;
esac
