# The HiFive Premier P550 images, composed by scarlet-sdk's lib.mkImages
# (nix/packages.nix). The root filesystem is the ext2 image in the disk's
# second partition, which the SD driver exposes as mmcblk0p2.
s:
let
  # Keys that may log in as root over SSH, from a file outside the
  # repository: P550_AUTHORIZED_KEYS=~/.ssh/id_rsa.pub with --impure. Without
  # it root has no key, and SSH has no way in (root has no password there).
  authorizedKeys = builtins.getEnv "P550_AUTHORIZED_KEYS";
  rootKeys =
    if authorizedKeys == "" then
      [ ]
    else
      [
        {
          kind = "copy";
          source = builtins.path {
            path = /. + authorizedKeys;
            name = "authorized_keys";
          };
          to = "/root/.ssh/authorized_keys";
        }
      ];
in
{
  rootfs = {
    # root without a password, for the serial console only.
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-p550.ext2";
    # What the full RISC-V 64 image has on its root: the desktop, Buildroot's
    # Linux userspace, the experimental applications and the Rust toolchain.
    layers = [
      s.scarlet.full-buildroot
      { kind = "copy"; source = "${s.packages.guests}/hello/hello.bin"; to = "/guests/hello.bin"; }
      { kind = "copy"; source = "${s.packages.guests}/timer_test.bin"; to = "/guests/timer_test.bin"; }
      { kind = "copy"; source = s.here + "/layers/initramfs"; to = "/"; }
    ]
    ++ rootKeys;
  };
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-p550.cpio";
    layers = [
      s.scarlet.sgfx-native
      s.scarlet.base
      s.scarlet.cli-utils
      s.packages.ushv
      { kind = "copy"; source = "${s.packages.guests}/hello/hello.bin"; to = "/guests/hello.bin"; }
      { kind = "copy"; source = "${s.packages.guests}/timer_test.bin"; to = "/guests/timer_test.bin"; }
      { kind = "copy"; source = s.here + "/layers/initramfs"; to = "/"; }
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-p550.img";
    # rootwait: init retries the mount until the SD partition is there.
    # The ESP is mounted at /boot, so a new kernel or initramfs can be copied
    # to /boot/boot over SSH without writing the whole card again.
    cmdline = "console=ttyS0 root=/dev/mmcblk0p2 rootfstype=ext2 rootwait boot=/dev/mmcblk0p1 bootfstype=fat32";
    # The device tree in ESWIN's U-Boot describes the UART as "synopsys,uart0" without
    # an interrupt, so Limine passes the kernel Linux's board device tree.
    dtb = "${s.packages.dtb}";
    deps = [ "initramfs" ];
    layers = [ { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; } ];
  };
  # A whole disk for a USB stick or SD card, for U-Boot to find the ESP on.
  disk = {
    format = "gpt";
    output = ".scarlet/images/scarlet-p550.img";
    deps = [ "boot" "rootfs" ];
    partitions = [
      { source = "boot"; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
}
