# Scarlet on EIC7700

Board integration and drivers for running
[Scarlet](https://github.com/petitstrawberry/Scarlet) on boards with the ESWIN
EIC7700 SoC (four SiFive P550 cores).

| Board | Project | State |
| --- | --- | --- |
| SiFive HiFive Premier P550 | `projects/riscv64-hifive-premier-p550-limine` | Boots to a shell on the serial console |

## Layout

- `projects/` holds one project per board: the BSP, `scarlet.toml` and `images.nix`.
- `drivers/` holds the SoC's driver crates, shared by the boards.
  - `uart/dw-apb-uart`: the Synopsys DesignWare UART, with interrupt-driven input.
  - `clk/eic7700-crg`: the clock gates and resets the other drivers use.
  - `thermal/eic7700-fan`: the temperature sensors, the fan's PWM and its
    tachometer. `cat /dev/thermal` shows the temperature and the fan speed.

There is no storage, network or USB driver yet, so the system runs from the
initramfs and keeps nothing across a reboot. The serial console is a root shell
without a login.

The hypervisor is enabled. `ushv /guests/hello.bin` runs a small guest that
prints one line and exits.

## Build

```sh
nix build --accept-flake-config .#scarlet-image-p550
```

The result holds a GPT disk image with one EFI system partition: Limine, the
kernel, the initramfs and the board's device tree. `scarlet-boot-p550` is that
partition alone, and `scarlet-kernel-p550` the kernel.

The device tree is Linux's, built from a pinned mainline revision, with the
`riscv,isa` strings Limine needs and the project's `fan.dtsi` added. ESWIN's U-Boot tree describes the UART
without its interrupt, so Limine passes the kernel this one.

`scarlet.toml`, the drivers' `Cargo.toml` and the flake's `scarlet` input name
one Scarlet revision; move them together.

## Boot

Write the image to a microSD card or USB stick. The vendor U-Boot looks for a
boot entry on the SD card, USB, SATA and then eMMC. The console is the SoC's
UART on the rear USB-C port, 115200 8N1.

## License

GPL-2.0-only. See [LICENSE](LICENSE).
