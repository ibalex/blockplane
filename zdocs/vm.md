# Test VM

`scripts/vm.sh` runs a QEMU VM with its own kernel, ZFS and the other storage tools, and
13 spare virtual disks, so tests never touch this machine's disks. It runs as your
normal user (no root, no libvirt). See the comment at the top of the script for what it
needs and the settings it reads.

```console
$ scripts/vm.sh test create     # ~5 min: Debian 13 image, ZFS (DKMS), mdadm, LVM, Btrfs,
                                # LUKS, mergerfs, SnapRAID, Rust; then the clean snapshot
$ scripts/vm.sh test check      # copy this checkout in, cargo test, build bp,
                                # run tests/integration.sh as root
$ scripts/vm.sh test lifecycle  # build bp, run tests/lifecycle.sh as root (~2 min);
                                # `lifecycle btrfs` runs only that part (and mergerfs)
$ scripts/vm.sh test install    # just build bp and install it as /usr/local/bin/bp
$ scripts/vm.sh test populate   # one array of each kind, bpdisk13 stays free
$ scripts/vm.sh test ssh bp ls
$ scripts/vm.sh test degrade    # fail a disk of the md array
$ scripts/vm.sh test reset      # back to the clean snapshot, in seconds
```

## The clean snapshot

`create` stops the VM right after cloud-init has installed the tools and takes a qcow2
snapshot named `clean` of the system disk and every spare disk. Nothing has been set
up yet at that point: no arrays, no fstab entries, no bp. `reset` stops the VM, restores
that snapshot on every disk and boots again, so any settings and arrays made since are
gone. `populate` builds the sample arrays again when you want them.

## Build speed

`install` (and `check`) build with the `fast` cargo profile: no optimisation, no LTO,
incremental, so after a small change the rebuild takes seconds instead of minutes. The
build directory stays in the VM between installs, but `reset` rolls it back too, so
the first install after a reset compiles everything again. For the binary users get,
`BP_VM_PROFILE=release scripts/vm.sh test install` (LTO, one codegen unit: slow to build).

On a box without the VM: `cargo build --profile fast`, binary in `target/fast/bp`.

## Sample arrays (`populate`)

| Array | Disks | What |
|---|---|---|
| `tank` | bpdisk1-3 | ZFS raidz1, datasets, a zvol, an encrypted dataset (passphrase `testvm-passphrase`) |
| `data` | bpdisk4-6 | mdadm raid5 with Btrfs on top, subvolumes `@data` (/srv/data) and `@snapshots` |
| `vgtest` | bpdisk7 | LUKS (key file in /etc/blockplane-test) with an LVM VG: `data` (ext4, /srv/lv) and `swap` |
| `backup` | bpdisk8-9 | Btrfs raid1, /backup |
| `storage` | bpdisk10-12 | mergerfs over two XFS disks (/mnt/disk1, /mnt/disk2), SnapRAID parity on /mnt/parity1 |

They are in fstab, crypttab and mdadm.conf, so they come back after `stop` and `start`.

## Safety

Every command sent over SSH first checks that the machine on the other end is a QEMU
guest (DMI vendor), so a port mix-up can't run disk commands on a real host.
