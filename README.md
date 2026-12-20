# Scarlet on EIC7700

Board integration and drivers for running
[Scarlet](https://github.com/petitstrawberry/Scarlet) on boards with the ESWIN
EIC7700 SoC (four SiFive P550 cores).

| Board | Project | State |
| --- | --- | --- |
| SiFive HiFive Premier P550 | `projects/riscv64-hifive-premier-p550-limine` | Boots to a shell on the serial console; Ethernet, USB host and the SD card work |

## Layout

- `projects/` holds one project per board: the BSP, `scarlet.toml` and `images.nix`.
- `drivers/` holds the SoC's driver crates, shared by the boards.
  - `uart/dw-apb-uart`: the Synopsys DesignWare UART, with interrupt-driven input.
  - `clk/eic7700-crg`: the clock gates and resets the other drivers use.
  - `thermal/eic7700-fan`: the temperature sensors, the fan's PWM and its
    tachometer. `cat /dev/thermal` shows the temperature and the fan speed.
  - `net/eic7700-dwmac`: the Synopsys DWC Ethernet QoS MAC (eth0) with its
    RTL8211F PHY. It takes an address over DHCP at boot.
  - `mmc/eic7700-sdhci`: the SD card slot, through Scarlet's SDHCI host with
    PIO transfers. The card shows up as `mmcblk0`.
  - `usb/eic7700-dwc3`: the USB 3 controllers as xHCI hosts.
  - `phy/rtl8211f`: a placeholder for the Ethernet PHY.

The root filesystem is the ext2 partition on the SD card (`mmcblk0p2`), so
what is written there stays across a reboot. `tools/devboot.py` writes the whole
image again when the image changes, which resets that partition too; with
`--no-write` it leaves the card as it is. The serial
console is a root shell without a login.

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
`riscv,isa` strings Limine needs and the project's `board.dtsi` added: the fan,
the SD slot, USB and Ethernet, which mainline does not describe. ESWIN's U-Boot
tree describes the UART without its interrupt, so Limine passes the kernel this
one.

`scarlet.toml`, the drivers' `Cargo.toml` and the flake's `scarlet` input name
one Scarlet revision; move them together.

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
and resets once more to boot it. An image it has already written is booted as it
is. **It overwrites whatever card is in the SD slot.**

So build in one terminal and press Ctrl-T in the console. That power-cycles the
SoC through the board's management controller, on the next serial port, even
when the system hangs, and turns the SoC on if it is off. `--power on`, `off`
and `status` do only that. Ctrl-] leaves the console. A second instance shares the
console of the first.

For scripts, `--run` runs a line in the board's shell and prints the output. It
shares the console that is open. With `--reset` it first boots the current
image, and a kernel panic or a timeout makes it fail:

```sh
tools/devboot.py /dev/cu.usbserial-102 --reset --run 'cat /dev/thermal'
```

## License

GPL-2.0-only. See [LICENSE](LICENSE).
