# blockplane

Blockplane is a TUI (terminal user interface) and command-line tool for managing Linux storage. It wraps `zfs`, `btrfs`, `mdadm`, `lvm`, `mergerfs`, `snapraid`, `lsblk`, `mount` and more.

⚠ Early version. It can erase disks, so try it on a test machine first.

![bp configure: every array with its disks, volumes, snapshots and jobs in one table, a faulty disk highlighted, and its details below](zdocs/img/configure.png)

## Install

Build it from git, or download it ready-made.

**Build from git.** Needs git, a C linker and Rust 1.85 or newer:

```console
$ sudo apt install git gcc cargo      # Debian 13; with an older Rust, use https://rustup.rs
$ git clone https://github.com/ibalex/blockplane.git
$ cd blockplane
$ cargo build --release --locked
$ sudo install -m 755 target/release/bp /usr/local/bin/bp
```

**Download.** One static file for any Linux system (for ARM, `arm64` instead of `x86_64`):

```console
$ curl -fLO https://github.com/ibalex/blockplane/releases/latest/download/bp-linux-x86_64
$ curl -fLO https://github.com/ibalex/blockplane/releases/latest/download/SHA256SUMS
$ sha256sum --check --ignore-missing SHA256SUMS
$ sudo install -m 755 bp-linux-x86_64 /usr/local/bin/bp
```

Then `bp doctor` shows which storage tools are missing and how to install them. bp runs the
usual ones (`zpool`, `mdadm`, `btrfs`, ...), so you only need those for the storage you want.
It is tested on Debian 13 and Ubuntu 26.04; schedules need systemd.

## Use

```console
$ sudo bp configure     # the screen above: see everything, change it, add arrays
$ bp ls                 # volumes, arrays, disks: one table each
$ bp check              # health of every array and disk (Nagios exit codes)
$ bp repair tank        # what is wrong with an array, and the fix step by step
$ bp snapshot           # ZFS and Btrfs snapshots; bp schedule runs them on timers
$ bp --dry-run zfs pool create tank mirror sdf sdg   # the exact commands, nothing changed
```

`bp --help` lists the rest. Listings, checks and dry runs also come as `--json`. bp reads
most things without root; for SMART data, LVM sizes and changes it uses `sudo -n` when it
isn't root (`--no-sudo` turns that off).

![Making a new array in bp configure: each layout with its usable size, how many disks can fail and what it is good for](zdocs/img/new-array.png)

## Storage models

![Storage models: nested (ZFS, mdadm + Btrfs), carved (mdadm + LVM) and merged (mergerfs + SnapRAID), each drawn from disks at the bottom up through arrays, volumes, datasets or subvolumes, and snapshots, with brackets marking which tool owns each layer](zdocs/img/storage-models.svg)

- <sub>**Other layouts work too**: these four are what bp is built around, but they aren't the only ones. Btrfs can use its own RAID straight on the disks (`bp btrfs create` on two or more disks makes RAID1), and LVM can do RAID itself (made with `lvcreate`; bp shows and checks it but builds redundant LVM only on mdadm).</sub>
- <sub>**Follow best practice for any other layout**: for example, don't use Btrfs's own RAID5/6 when Btrfs is on its own (see the note under the table); use RAID1, RAID1C3 or RAID10 there, or put Btrfs on mdadm.</sub>

## Comparisons

| | ZFS | mdadm + Btrfs | mdadm + LVM | mergerfs + SnapRAID |
|---|:-:|:-:|:-:|:-:|
| Redundancy (mirror, RAID5/6-style parity) | ✓ | ✓ | ✓ | ✓ |
| Data protection | Real time | Real time | Real time | Nightly¹ |
| Auto-repair | ✓ | ✓ | ✓ | Nightly¹ |
| Detects corruption | On read and scrub | On read and scrub | ✗ | On scrub |
| Repairs corruption | Automatic | ✗ | ✗ | Nightly¹ |
| Snapshots | ✓ | ✓ | Not in bp yet | ✗ |
| Shared free space² | ✓ | ✓ | ✗ | ✓ |
| Hot spare, rebuilds on its own³ | ✓ | ✓ | ✓ | ✗ |
| Compression | ✓ | ✓ | ✗ | ✗ |
| SSD cache | ✓ | ✗ | lvmcache | ✗ |
| Grow by one disk | OpenZFS 2.3+ | ✓ | ✓ | ✓ |
| Mixed disk sizes use their full size | ✗ | ✗ | ✗ | ✓ |
| Each disk readable on its own | ✗ | ✗ | ✗ | ✓ |
| Idle disks can spin down | ✗ | ✗ | ✗ | ✓ |
| No out-of-tree kernel module⁴ | ✗ | ✓ | ✓ | ✓ |

- <sub>**Why Btrfs sits on mdadm**: Btrfs's own RAID5/6 is still not considered reliable ([status](https://btrfs.readthedocs.io/en/latest/Status.html)), so bp pairs Btrfs with mdadm, which handles every standard RAID level (0, 1, 4, 5, 6, 10). Btrfs then adds subvolumes, snapshots, checksums and compression on top.</sub>
- <sub>¹ **SnapRAID nightly**: parity is updated by bp's nightly schedule (`snapraid sync`), so files changed since the last sync aren't protected yet. The same run then scrubs and repairs only the blocks the scrub flagged. A failed disk still needs a manual rebuild (`bp replace`).</sub>
- <sub>² **Shared free space**: every dataset or subvolume draws from the whole array's free space, with optional quotas. LVM volumes have fixed sizes that you grow or shrink by hand. With mergerfs, new files go to whichever disk has room.</sub>
- <sub>³ **Hot spare**: ZFS (with the ZFS event daemon) and mdadm start rebuilding onto a spare disk by themselves when a disk fails; Btrfs and LVM get this from the mdadm array under them. SnapRAID has no spares: a failed disk is rebuilt by hand.</sub>
- <sub>⁴ **Out-of-tree module**: ZFS isn't part of the Linux kernel (license), so it comes as a separate module. Debian needs the `contrib` repository and builds it with DKMS on every kernel update (kernel headers required; a failed build means no pools after the reboot). Ubuntu ships it prebuilt. RHEL-family systems need the OpenZFS repository. The others use what's already in the kernel (mergerfs runs in user space through FUSE).</sub>

## Testing

`cargo test` runs unit tests and checks the output against recorded machines in
`tests/fixtures/`. `tests/integration.sh` builds real arrays on loop devices, and
`tests/lifecycle.sh` takes every storage type through create, mount, move, snapshot,
rollback and destroy with bp itself, plus a test for each bug found by hand (CI runs both;
they refuse to run anywhere but a GitHub-hosted runner or a QEMU VM).
`scripts/vm.sh` gives you a throwaway VM with every backend; see [zdocs/vm.md](zdocs/vm.md).
`cargo build --profile fast` rebuilds in seconds after a small change (`target/fast/bp`).

## License

GPL-3.0-or-later, see [LICENSE](LICENSE). How bp is designed: [zdocs/spec-rust.md](zdocs/spec-rust.md).
