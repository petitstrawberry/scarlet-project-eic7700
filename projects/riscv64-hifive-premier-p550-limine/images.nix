# The HiFive Premier P550 images, composed by scarlet-sdk's lib.mkImages
# (nix/packages.nix). The root filesystem is the ext2 image in the disk's
# second partition, which the SD driver exposes as mmcblk0p2.
s: {
  rootfs = {
    # root without a password, for the serial console only.
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-p550.ext2";
    layers = [
      s.scarlet.base
      s.scarlet.cli-utils
      s.packages.ushv
      { kind = "copy"; source = "${s.packages.guests}/hello/hello.bin"; to = "/guests/hello.bin"; }
      { kind = "copy"; source = "${s.packages.guests}/timer_test.bin"; to = "/guests/timer_test.bin"; }
      { kind = "copy"; source = s.here + "/layers/initramfs"; to = "/"; }
    ];
  };
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-p550.cpio";
    layers = [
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
    cmdline = "console=ttyS0 root=/dev/mmcblk0p2 rootfstype=ext2 rootwait";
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
