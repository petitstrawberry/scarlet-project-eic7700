# Scarlet on EIC7700

Board integration and drivers for running
[Scarlet](https://github.com/petitstrawberry/Scarlet) on boards with the ESWIN
EIC7700 SoC (four SiFive P550 cores).

| Board | Project | State |
| --- | --- | --- |
| SiFive HiFive Premier P550 | `projects/riscv64-hifive-premier-p550-limine` | Boots to a shell on the serial console; Ethernet, USB host and the SD card work |

The image has what Scarlet's full RISC-V 64 image has: the desktop,
Buildroot's Linux userspace, the experimental applications and the Rust
toolchain, with the kernel's Linux, Android and xv6 ABIs. The board has no
display driver yet, so the desktop has nothing to draw on.

The root filesystem is the ext2 partition on the SD card (`mmcblk0p2`), so
what is written there stays across a reboot. `tools/devboot.py` writes that
partition again only when the image's root filesystem changes, which resets
it; with `--no-write` it leaves the card as it is. The serial console asks for
a login: `root` with an empty password.

The hypervisor is enabled. `ushv /guests/hello.bin` runs a small guest that
prints one line and exits.

## Build

```sh
nix build --accept-flake-config .#scarlet-image-p550
```

The result holds a GPT disk image with two partitions: an EFI system partition
with Limine, the kernel, the initramfs and the board's device tree, and an ext2
root filesystem. `scarlet-boot-p550` is that
partition alone, and `scarlet-kernel-p550` the kernel.

The device tree is Linux's, built from a pinned mainline revision, with the
`riscv,isa` strings Limine needs and the project's `board.dtsi` added, for the
devices mainline does not describe. ESWIN's U-Boot
tree describes the UART without its interrupt, so Limine passes the kernel this
one.

`scarlet.toml`, the drivers' `Cargo.toml` and the flake's `scarlet` input name
one Scarlet revision; move them together.

Root has no password, and SSH takes none for root, so SSH lets in only the
keys built into the image. They come from a file outside the repository:

```sh
P550_AUTHORIZED_KEYS=$HOME/.ssh/id_rsa.pub nix build --impure --accept-flake-config .#scarlet-image-p550
```

## Boot

Write the image to a microSD card or USB stick. The vendor U-Boot looks for a
boot entry on the SD card, USB, SATA and then eMMC. The console is the SoC's
UART on the rear USB-C port, 115200 8N1.

### Without moving the card

`tools/devboot.py` is a serial console that puts the current image on the board
at every reset. The board needs a network cable and an SD card that stays in.

```sh
tools/devboot.py /dev/cu.usbserial-102
```

Whenever U-Boot starts, it fetches the image over TFTP, writes it to the SD card
and resets once more to boot it. It writes only the partition table and the
partitions that changed since it last wrote the card, each one whole, so a new
kernel costs the 80 MB EFI system partition and not the 1.6 GB root
filesystem. `.scarlet/devboot-card.json` remembers what the card has;
`--write-all` writes everything, for a new card. **It overwrites whatever card
is in the SD slot.**

When this machine's own TFTP server has the port, devboot hands it the files,
at about 6 MB/s. Otherwise devboot serves them itself, several blocks before
each acknowledgement.

So build in one terminal and press Ctrl-T in the console. That power-cycles the
SoC through the board's management controller, on the next serial port, even
when the system hangs, and turns the SoC on if it is off. `--power on`, `off`
and `status` do only that. Ctrl-] leaves the console. A second instance shares the
console of the first.

For scripts, `--run` runs a line in the board's shell and prints the output. It
shares the console that is open. With `--reset` it first boots the current
image and logs in as root, and a kernel panic or a timeout makes it fail:

```sh
tools/devboot.py /dev/cu.usbserial-102 --reset --run 'cat /dev/thermal'
```

### Over SSH

The EFI system partition is mounted read-write at `/boot`, so a new kernel or
initramfs goes into `/boot/boot` over SFTP and boots after a reset, without
writing the card again:

```sh
nix build --accept-flake-config .#scarlet-kernel-p550
sftp root@<board> <<< "put result/kernel.elf /boot/boot/kernel"
```

## License

GPL-2.0-only. See [LICENSE](LICENSE).
