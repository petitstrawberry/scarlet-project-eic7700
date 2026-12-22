#![no_std]

//! ESWIN EIC7700 SD host controller binding.
//!
//! The generic Scarlet SDHCI host does the protocol and the transfers.
//! This binding adds what the EIC7700 needs around it, as ESWIN's own
//! driver (sdhci-of-eswin-sdio.c) does: it tells the HSP block that the
//! clocks and the host voltage are stable, configures the pad PHY after
//! every full reset, and makes the card clock with the core clock divider
//! in the CRG, leaving the SDHCI divider at zero. Data moves by ADMA2 through
//! the host's bounce buffer, which the CCache keeps coherent; if the host
//! cannot set ADMA2 up, it stays on the buffer register.

extern crate alloc;

use alloc::{boxed::Box, string::String, sync::Arc, vec, vec::Vec};

use scarlet::{
    arch::mmio,
    device::{
        Device,
        clk::ClkHandle,
        iommu::DmaContext,
        manager::{DeviceManager, DriverPriority},
        mmc::MmcBusWidth,
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, PlatformProbeOptions,
            resource::PlatformDeviceResourceType,
        },
    },
    drivers::mmc::{
        core::MmcBlockDevice,
        sdhci::{SdhciHost, SdhciHostConfig},
    },
    println, time, vm,
};

/// HSP CSR block and the two MSHC1 (SD slot) words in it.
const HSP_BASE: u64 = 0x5044_0000;
const HSP_MSHC1_INT_STATUS: usize = 0x608;
const HSP_MSHC1_PWR_CTRL: usize = 0x60c;
/// Card, AXI, base and timer clock stable.
const MSHC_INT_CLK_STABLE: u32 = (1 << 28) | (1 << 16) | (1 << 8) | 1;
const MSHC_HOST_VAL_STABLE: u32 = 1;

/// SYS_CRG and the MSHC1 core clock control word in it.
const CRG_BASE: u64 = 0x5182_8000;
const CRG_MSHC1_CORE_CLK: usize = 0x164;
const CORE_CLK_SEL_208M: u32 = 1 << 0;
const CORE_CLK_SEL_XTAL: u32 = 1 << 20;
const CORE_CLK_DIVIDER_SHIFT: u32 = 4;
const CORE_CLK_DIVIDER_MASK: u32 = 0xfff;
const CORE_CLK_ENABLE: u32 = 1 << 16;
const CLK_208M: u32 = 208_000_000;
const CLK_200M: u32 = 200_000_000;

/// SDHCI clock control and the DWC MSHC pad PHY registers.
const CLOCK_CONTROL: usize = 0x2c;
const CLOCK_CARD_ENABLE: u16 = 1 << 2;
const PHY_CNFG: usize = 0x300;
const PHY_CMDPAD_CNFG: usize = 0x304;
const PHY_DATAPAD_CNFG: usize = 0x306;
const PHY_CLKPAD_CNFG: usize = 0x308;
const PHY_RSTNPAD_CNFG: usize = 0x30c;
const PHY_SDCLKDL_CNFG: usize = 0x31d;
const PHY_SDCLKDL_DC: usize = 0x31e;
const PHY_RSTN: u32 = 1 << 0;
const PHY_UPDATE_DELAY_CODE: u8 = 1 << 4;
/// 33 ohm drive strength (P and N) in PHY_CNFG bits 23:16.
const PHY_DRIVE_33_OHM: u32 = 0xee << 16;
const PHY_SLEW_2: u16 = (2 << 5) | (2 << 9);
const PHY_PULL_UP: u16 = 1 << 3;
const PHY_RXSEL_1: u16 = 1;
/// The vendor board tree's delay_code for the SD slot.
const PHY_DELAY_CODE: u8 = 0x55;

fn probe(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let manager = DeviceManager::get_manager();
    let mut clocks = Vec::new();
    for index in 0..3 {
        let clock = manager.resolve_clk_by_index(device, index)?;
        clock
            .prepare_enable()
            .map_err(|_| "eic7700-sdhci: failed to enable a clock")?;
        clocks.push(clock);
    }
    let memory = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("eic7700-sdhci: no memory resource")?;
    let size = memory.size()?;
    if size < 0x100 {
        return Err("eic7700-sdhci: registers do not fit the memory resource");
    }
    let base = vm::ioremap(memory.start, size)?;
    let hsp = vm::ioremap(HSP_BASE, 0x2000)?;
    let crg = vm::ioremap(CRG_BASE, 0x1000)?;
    // SAFETY: Both CSR blocks are mapped above and the offsets are inside.
    unsafe {
        mmio::write32(hsp + HSP_MSHC1_INT_STATUS, MSHC_INT_CLK_STABLE);
        mmio::write32(hsp + HSP_MSHC1_PWR_CTRL, MSHC_HOST_VAL_STABLE);
    }
    // SAFETY: The SDHCI block is mapped above; these are read-only registers.
    let (version, caps0, caps1) = unsafe {
        (
            mmio::read16(base + 0xfe),
            mmio::read32(base + 0x40),
            mmio::read32(base + 0x44),
        )
    };
    println!(
        "[eic7700-sdhci] version {:#06x} capabilities {:#010x} {:#010x}",
        version, caps0, caps1
    );
    let mut host = SdhciHost::new_with_base_clock_and_config(
        base,
        false,
        CLK_200M,
        SdhciHostConfig {
            single_power_write: true,
            write_readback: true,
            external_card_detect: true,
            ..Default::default()
        },
    );
    // The controller is not behind an IOMMU, and reaches all of memory.
    match host.enable_adma2(&DmaContext::direct()) {
        Ok(()) => println!("[eic7700-sdhci] ADMA2 enabled"),
        Err(error) => println!("[eic7700-sdhci] {}; using PIO", error),
    }
    let name: &'static str = "mmcblk0";
    let block = match MmcBlockDevice::probe_sd(
        name,
        Box::new(Wrapped {
            host,
            base,
            crg,
            _clocks: clocks,
        }),
        MmcBusWidth::Four,
    ) {
        Ok(block) => block,
        Err(error) => {
            println!("[eic7700-sdhci] no card: {}", error.as_str());
            vm::iounmap(base);
            return Err("eic7700-sdhci: no card");
        }
    };
    let card = block.card_info();
    println!(
        "[eic7700-sdhci] {}: {} sectors ({} MiB)",
        name,
        card.sector_count(),
        card.sector_count() * 512 / (1024 * 1024),
    );
    let registered: Arc<dyn Device> = Arc::new(block);
    DeviceManager::get_manager().register_device_with_name(String::from(name), registered);
    Ok(())
}

struct Wrapped {
    host: SdhciHost,
    base: usize,
    crg: usize,
    _clocks: Vec<ClkHandle>,
}

impl Wrapped {
    fn card_clock_off(&self) {
        // SAFETY: `base` maps the controller for the driver's lifetime.
        unsafe {
            let clock = mmio::read16(self.base + CLOCK_CONTROL);
            mmio::write16(self.base + CLOCK_CONTROL, clock & !CLOCK_CARD_ENABLE);
        }
    }

    /// Pad PHY setup; a full SDHCI reset clears it.
    fn configure_phy(&self) {
        self.card_clock_off();
        let pad = PHY_SLEW_2 | PHY_PULL_UP | PHY_RXSEL_1;
        // SAFETY: As in `card_clock_off`; these are the controller's PHY registers.
        unsafe {
            mmio::write32(self.base + PHY_CNFG, PHY_DRIVE_33_OHM & !PHY_RSTN);
            mmio::write16(self.base + PHY_CMDPAD_CNFG, pad);
            mmio::write16(self.base + PHY_DATAPAD_CNFG, pad);
            mmio::write16(self.base + PHY_CLKPAD_CNFG, PHY_SLEW_2);
            time::udelay(2000);
            mmio::write16(self.base + PHY_RSTNPAD_CNFG, pad);
            mmio::write32(self.base + PHY_CNFG, PHY_DRIVE_33_OHM | PHY_RSTN);
            mmio::write8(self.base + PHY_SDCLKDL_CNFG, PHY_UPDATE_DELAY_CODE);
            mmio::write8(self.base + PHY_SDCLKDL_DC, PHY_DELAY_CODE);
            mmio::write8(self.base + PHY_SDCLKDL_CNFG, 0);
        }
    }

    /// Sets the CRG core clock as close to `hz` as it can, not above it,
    /// and returns the rate it produces.
    fn set_core_clock(&self, hz: u32) -> u32 {
        let (select, source) = if CLK_208M % hz == 0 {
            (CORE_CLK_SEL_208M, CLK_208M)
        } else {
            (0, CLK_200M)
        };
        let mut div = 1;
        while div <= CORE_CLK_DIVIDER_MASK && source / div > hz {
            div += 1;
        }
        let divide = if div <= 2 { 2 } else { div * 2 };
        let at = self.crg + CRG_MSHC1_CORE_CLK;
        // SAFETY: `crg` maps the clock controller for the driver's lifetime.
        unsafe {
            let mut value = mmio::read32(at) & !CORE_CLK_ENABLE;
            mmio::write32(at, value);
            time::udelay(100);
            value &= !(CORE_CLK_DIVIDER_MASK << CORE_CLK_DIVIDER_SHIFT);
            value |= (divide & CORE_CLK_DIVIDER_MASK) << CORE_CLK_DIVIDER_SHIFT;
            value &= !(CORE_CLK_SEL_208M | CORE_CLK_SEL_XTAL);
            value |= select;
            mmio::write32(at, value);
            time::udelay(100);
            mmio::write32(at, value | CORE_CLK_ENABLE);
            time::udelay(1000);
        }
        source / (divide / 2)
    }
}

impl scarlet::device::mmc::MmcHost for Wrapped {
    fn reset(&mut self) -> scarlet::device::mmc::MmcResult<()> {
        self.host.reset()?;
        self.configure_phy();
        Ok(())
    }
    fn set_clock(&mut self, hz: u32) -> scarlet::device::mmc::MmcResult<()> {
        self.host.set_clock(0)?;
        if hz == 0 {
            return Ok(());
        }
        // The card clock is the core clock: the SDHCI divider stays at zero.
        let rate = self.set_core_clock(hz);
        self.host.set_base_clock_hz(rate)?;
        self.host.set_clock(rate)?;
        time::udelay(2000);
        Ok(())
    }
    fn set_bus_width(&mut self, width: MmcBusWidth) -> scarlet::device::mmc::MmcResult<()> {
        self.host.set_bus_width(width)
    }
    fn set_timing(
        &mut self,
        timing: scarlet::device::mmc::MmcTiming,
    ) -> scarlet::device::mmc::MmcResult<()> {
        self.host.set_timing(timing)
    }
    fn card_present(&self) -> bool {
        true
    }
    fn is_removable(&self) -> bool {
        true
    }
    fn max_blocks_per_transfer(&self) -> usize {
        self.host.max_blocks_per_transfer()
    }
    fn send_command(
        &mut self,
        command: scarlet::device::mmc::MmcCommand,
        data: Option<scarlet::device::mmc::MmcData<'_>>,
    ) -> scarlet::device::mmc::MmcResult<scarlet::device::mmc::MmcResponse> {
        self.host.send_command(command, data)
    }
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-sdhci: the block device is permanent")
}

fn register_driver() {
    let options = PlatformProbeOptions {
        deassert_resets: true,
        resolve_iommu: false,
        resolve_dma: false,
    };
    let driver = PlatformDeviceDriver::new(
        "eic7700-sdhci",
        probe,
        remove,
        vec!["eswin,eic7700-dwcmshc", "snps,dwcmshc-sdhci"],
    )
    .with_probe_options(options);
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
}

scarlet::driver_initcall!(register_driver);

#[used]
static SCARLET_DRIVER_EIC7700_SDHCI_ANCHOR: fn() = force_link;

/// Keeps the driver's initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
