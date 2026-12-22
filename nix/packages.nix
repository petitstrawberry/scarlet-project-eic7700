# The kernel is scarlet-sdk's lib.mkKernel over this repository's BSP and
# driver modules; the images are lib.mkImages over the project's images.nix,
# which layers Scarlet's bundles (the Scarlet input's `bundles` output).
{
  pkgs,
  # The Scarlet flake: the kernel source and the userspace bundles.
  scarlet,
  scarlet-sdk,
  # scarlet-rust-nix: the Rust toolchain and its Cargo builders.
  rustNix,
}:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;
  sdk = scarlet-sdk.packages.${system}.cargo-scarlet;
  toolchain = rustNix.packages.${system}.scarlet-rust-toolchain;
  root = ../.;

  project = "riscv64-hifive-premier-p550-limine";
  projectDir = "/projects/${project}";

  scarletGit = "https://github.com/petitstrawberry/Scarlet";
  # Changes the pinned Scarlet does not have yet: the fan's temperature samples
  # kept off the console (Scarlet #796), DMA cache maintenance through the
  # CCache (#795), timing-jitter entropy (its kernel part: the userspace
  # comes from the unpatched input), ADMA2 on SDHCI 4.10/4.20 hosts, and UHS
  # for an SD card the firmware left at 1.8 V.
  # Drop each patch once the pinned Scarlet has it.
  kernelSource = pkgs.applyPatches {
    name = "scarlet-source";
    src = scarlet;
    patches = [
      ./quiet-thermal-samples.patch
      ./ccache-dma-maintenance.patch
      ./jitter-entropy.patch
      ./sdhci-v4-adma2.patch
      ./sd-card-already-1v8.patch
    ];
  };
  # The kernel and the userspace must come from one Scarlet.
  kernelRev = (lib.importTOML (root + "${projectDir}/scarlet.toml")).bsp.kernel.source.rev or null;
  kernel =
    assert lib.assertMsg (kernelRev == scarlet.rev)
      "${projectDir}/scarlet.toml pins the kernel at ${toString kernelRev}, but the scarlet input is ${scarlet.rev}";
    let
      src = lib.fileset.toSource {
        inherit root;
        fileset = lib.fileset.unions [
          (root + "${projectDir}/scarlet.toml")
          (lib.fileset.difference (root + "${projectDir}/bsp") (
            lib.fileset.maybeMissing (root + "${projectDir}/bsp/target")
          ))
          (root + "/drivers")
        ];
      };
      cargoLock = "${src}${projectDir}/bsp/Cargo.lock";
      vendor = rustNix.lib.vendorCargoDeps {
        inherit pkgs;
        name = "scarlet-kernel-p550";
        lockFile = cargoLock;
        hash = "sha256-+N0GRMqw4ijyuLtSlFCtVAijE9Txsv4t14DKVjrT8ZM=";
      };
      # The kernel is bound to the Scarlet input by path while the drivers
      # name it by Git revision; without this Cargo would build both.
      cargoConfig = pkgs.runCommand "scarlet-kernel-p550-cargo-config" { } ''
        cat ${vendor}/.cargo/config.toml > $out
        cat >> $out <<EOF

        [patch."${scarletGit}"]
        scarlet = { path = "${kernelSource}/kernel" }
        scarlet-abi = { path = "${kernelSource}/user/lib/scarlet-abi" }
        EOF
      '';
    in
    scarlet-sdk.lib.mkKernel {
      inherit pkgs sdk toolchain cargoConfig cargoLock;
      name = "scarlet-kernel-p550";
      project = "${src}${projectDir}";
      target = "${scarlet}/kernel/targets/riscv64gc-unknown-none-elf.json";
      bindings."git:${scarletGit}#rev:${scarlet.rev}" = "${kernelSource}";
    };

  # Linux's device tree for the board, from one mainline revision.
  dtb =
    let
      rev = "01501348095533e86c662735e2b45e32950f77a6";
      fetch =
        name: hash:
        pkgs.fetchurl {
          url = "https://raw.githubusercontent.com/torvalds/linux/${rev}/arch/riscv/boot/dts/eswin/${name}";
          inherit hash;
        };
      soc = fetch "eic7700.dtsi" "sha256-cZSrbc6vhmC5NS88wfillMD0ErsZgjC0ZQ0OH9kH5NM=";
      board = fetch "eic7700-hifive-premier-p550.dts" "sha256-AAg+43rum7blPR6D1s8ZgoxVc5tgCYmZ1JhmYNe7WcI=";
    in
    pkgs.runCommand "eic7700-hifive-premier-p550.dtb" { nativeBuildInputs = [ pkgs.dtc ]; } ''
      cp --no-preserve=mode ${soc} eic7700.dtsi
      # Limine reads each hart's extensions from `riscv,isa`, which mainline
      # replaced by `riscv,isa-base` and `riscv,isa-extensions`.
      sed -i 's|^\(\s*\)riscv,isa-base = .*|&\n\1riscv,isa = "rv64imafdch_zicsr_zifencei_zba_zbb_sscofpmf";|' eic7700.dtsi
      # The board file's one preprocessor directive, in dtc's own syntax.
      sed 's|^#include "\(.*\)"|/include/ "\1"|' ${board} > board.dts
      cat ${root + "${projectDir}/board.dtsi"} >> board.dts
      dtc -I dts -O dtb -o $out board.dts
    '';

  limineEfi =
    let
      version = "12.4.0";
      binary = pkgs.fetchurl {
        url = "https://github.com/Limine-Bootloader/Limine/releases/download/v${version}/limine-binary.tar.gz";
        hash = "sha256-GeDxB/Avgh4c5qpLfIf23ytDUavCpkbMDVqt/RMqg9k=";
      };
    in
    pkgs.runCommand "limine-${version}-BOOTRISCV64.EFI" { } ''
      tar -xzf ${binary} --strip-components=1 --wildcards '*/BOOTRISCV64.EFI'
      cp BOOTRISCV64.EFI $out
    '';

  # What images.nix is written in: Scarlet's bundles and these packages.
  images = import (root + "${projectDir}/images.nix") {
    scarlet = scarlet.bundles.${system}.riscv64;
    packages = {
      inherit dtb;
      # The virtual machine monitor, which Scarlet bundles with the desktop.
      ushv = lib.filter (layer: layer.to or null == "/bin/ushv") (
        lib.flatten scarlet.bundles.${system}.riscv64.desktop
      );
      guests = "${scarlet}/guest_tests";
    };
    here = root + projectDir;
  };
  image =
    name: select:
    scarlet-sdk.lib.mkImages {
      inherit pkgs sdk images name select limineEfi;
      target = "riscv64gc-unknown-none-elf";
      kernel = "${kernel}/kernel.elf";
    };
in
{
  scarlet-kernel-p550 = kernel;
  scarlet-dtb-p550 = dtb;
  # The disk to write to a USB stick or SD card.
  scarlet-image-p550 = image "scarlet-image-p550" [ "disk" ];
  # Its EFI system partition alone.
  scarlet-boot-p550 = image "scarlet-boot-p550" [ "boot" ];
}
