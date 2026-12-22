#![no_std]

//! ESWIN EIC7700 SD and eMMC host controller binding.
//!
//! The generic Scarlet SDHCI host does the protocol and the transfers.
//! This binding adds what the EIC7700 needs around it, as ESWIN's own
//! driver (sdhci-of-eswin-sdio.c) does: it tells the HSP block that the
//! clocks and the host voltage are stable, configures the pad PHY after
//! every full reset, and makes the card clock with the core clock divider
//! in the CRG, leaving the SDHCI divider at zero. Data moves by ADMA2 through
//! the host's bounce buffer, which the CCache keeps coherent; if the host
//! cannot set ADMA2 up, it stays on the buffer register.
//!
//! UHS-I runs up to SDR104 with the vendor's software tuning, which sweeps
//! the PHY delay line and then the sample phase. The firmware hands the card
//! over at 1.8 V, and nothing here can cut its power, so the card layer
//! detects that and the host joins it at 1.8 V without CMD11.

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

/// HSP CSR block, which holds two words per MSHC.
const HSP_BASE: u64 = 0x5044_0000;
/// Card, AXI, base and timer clock stable.
const MSHC_INT_CLK_STABLE: u32 = (1 << 28) | (1 << 16) | (1 << 8) | 1;
const MSHC_HOST_VAL_STABLE: u32 = 1;

/// SYS_CRG and the MSHC1 core clock control word in it.
const CRG_BASE: u64 = 0x5182_8000;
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
/// Sampling delay line configuration (the vendor's SMPLDL_CNFG).
const PHY_SMPLDL_CNFG: usize = 0x320;
const PHY_SMPLDL_DEFAULT: u8 = (1 << 4) | (2 << 2);
const PHY_RSTN: u32 = 1 << 0;
const PHY_UPDATE_DELAY_CODE: u8 = 1 << 4;
/// The strobe pad of the eMMC slot.
const PHY_STBPAD_CNFG: usize = 0x30a;
/// The eMMC slot's EMMC_CTRL word; bit 0 marks the card as eMMC.
const EMMC_CTRL: usize = 0x52c;
const EMMC_CTRL_CARD_IS_EMMC: u32 = 1 << 0;
const PHY_SLEW_2: u16 = (2 << 5) | (2 << 9);
const PHY_PULL_UP: u16 = 1 << 3;
const PHY_RXSEL_1: u16 = 1;
/// What differs between the two MSHCs (values from ESWIN's drivers and the
/// vendor board tree).
struct Slot {
    base: u64,
    name: &'static str,
    /// HSP words that tell the MSHC its clocks and host voltage are stable.
    hsp_int_status: usize,
    hsp_power: usize,
    /// The core clock control word in the CRG.
    crg_core_clock: usize,
    /// PHY_CNFG drive strength (P and N, bits 23:16).
    drive: u32,
    delay_code: u8,
    emmc: bool,
}

const SLOTS: [Slot; 2] = [
    Slot {
        base: 0x5046_0000,
        name: "mmcblk0",
        hsp_int_status: 0x608,
        hsp_power: 0x60c,
        crg_core_clock: 0x164,
        drive: 0xee << 16,
        delay_code: 0x55,
        emmc: false,
    },
    Slot {
        base: 0x5045_0000,
        name: "mmcblk1",
        hsp_int_status: 0x508,
        hsp_power: 0x50c,
        crg_core_clock: 0x160,
        drive: 0x88 << 16,
        delay_code: 0x17,
        emmc: true,
    },
];

/// SDHCI registers the UHS steps use.
const PRESENT_STATE: usize = 0x24;
const DAT_LEVEL_SHIFT: u32 = 20;
const HOST_CONTROL2: usize = 0x3e;
const HOST_CONTROL2_1V8: u16 = 1 << 3;
const HOST_CONTROL2_UHS_MODE: u16 = 0x7;
const HOST_CONTROL2_EXECUTE_TUNING: u16 = 1 << 6;
const HOST_CONTROL2_TUNED_CLOCK: u16 = 1 << 7;
const CAPABILITIES_1: usize = 0x44;
const CLOCK_INTERNAL_ENABLE: u16 = 1 << 0;
const CLOCK_INTERNAL_STABLE: u16 = 1 << 1;
/// DWC MSHC software tuning: AT_CTRL's SW_TUNE_EN and the sample phase.
const AT_CTRL: usize = 0x540;
const AT_CTRL_SW_TUNE: u32 = 1 << 4;
const AT_STAT: usize = 0x544;
/// Widest passing window after which a sweep stops looking.
const TUNING_WINDOW_ENOUGH: u32 = 40;
/// Longest a whole tuning may take.
const TUNING_BUDGET_US: u64 = 5_000_000;

/// UHS-I modes the binding offers (function group 1 bits: SDR12, SDR25,
/// SDR50, SDR104).
const UHS_MODES: u8 = 0b1111;

/// The 64-byte pattern a card returns for CMD19 on a four-bit bus.
const TUNING_PATTERN: [u8; 64] = [
    0xff, 0x0f, 0xff, 0x00, 0xff, 0xcc, 0xc3, 0xcc, 0xc3, 0x3c, 0xcc, 0xff, 0xfe, 0xff, 0xfe, 0xef,
    0xff, 0xdf, 0xff, 0xdd, 0xff, 0xfb, 0xff, 0xfb, 0xbf, 0xff, 0x7f, 0xff, 0x77, 0xf7, 0xbd, 0xef,
    0xff, 0xf0, 0xff, 0xf0, 0x0f, 0xfc, 0xcc, 0x3c, 0xcc, 0x33, 0xcc, 0xcf, 0xff, 0xef, 0xff, 0xee,
    0xff, 0xfd, 0xff, 0xfd, 0xdf, 0xff, 0xbf, 0xff, 0xbb, 0xff, 0xf7, 0xff, 0xf7, 0x7f, 0x7b, 0xde,
];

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
    let slot = SLOTS
        .iter()
        .find(|slot| slot.base == memory.start)
        .ok_or("eic7700-sdhci: not one of the SoC's two MSHCs")?;
    let base = vm::ioremap(memory.start, size)?;
    let hsp = vm::ioremap(HSP_BASE, 0x2000)?;
    let crg = vm::ioremap(CRG_BASE, 0x1000)?;
    // SAFETY: Both CSR blocks are mapped above and the offsets are inside.
    unsafe {
        mmio::write32(hsp + slot.hsp_int_status, MSHC_INT_CLK_STABLE);
        mmio::write32(hsp + slot.hsp_power, MSHC_HOST_VAL_STABLE);
    }
    // SAFETY: The SDHCI block is mapped above; these are read-only registers.
    let (version, caps0, caps1, control1, control2, clock) = unsafe {
        (
            mmio::read16(base + 0xfe),
            mmio::read32(base + 0x40),
            mmio::read32(base + CAPABILITIES_1),
            mmio::read8(base + 0x28),
            mmio::read16(base + HOST_CONTROL2),
            mmio::read16(base + CLOCK_CONTROL),
        )
    };
    println!(
        "[eic7700-sdhci] {}: version {:#06x} capabilities {:#010x} {:#010x}; firmware left control {:#04x}/{:#06x} clock {:#06x} core clock {:#x}",
        slot.name,
        version,
        caps0,
        caps1,
        control1,
        control2,
        clock,
        // SAFETY: `crg` is mapped above.
        unsafe { mmio::read32(crg + slot.crg_core_clock) }
    );
    let mut host = SdhciHost::new_with_base_clock_and_config(
        base,
        slot.emmc,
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
    let name = slot.name;
    let wrapped = Box::new(Wrapped {
        host,
        slot,
        uhs_caps: if slot.emmc { 0 } else { caps1 },
        base,
        crg,
        _clocks: clocks,
    });
    let probed = if slot.emmc {
        MmcBlockDevice::probe_with_bus_width(name, wrapped, MmcBusWidth::Eight)
    } else {
        MmcBlockDevice::probe_sd(name, wrapped, MmcBusWidth::Four)
    };
    let block = match probed {
        Ok(block) => block,
        Err(error) => {
            println!("[eic7700-sdhci] {}: no card: {}", name, error.as_str());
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
    slot: &'static Slot,
    /// CAPABILITIES_1, read at probe: bit 0 SDR50, bit 1 SDR104.
    uhs_caps: u32,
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
        let clock_was_on = self.card_clock_enabled();
        self.card_clock_off();
        let pad = PHY_SLEW_2 | PHY_PULL_UP | PHY_RXSEL_1;
        let drive = self.slot.drive;
        // SAFETY: As in `card_clock_off`; these are the controller's PHY registers.
        unsafe {
            if self.slot.emmc {
                let control = mmio::read32(self.base + EMMC_CTRL);
                mmio::write32(self.base + EMMC_CTRL, control | EMMC_CTRL_CARD_IS_EMMC);
            }
            mmio::write32(self.base + PHY_CNFG, drive & !PHY_RSTN);
            mmio::write16(self.base + PHY_CMDPAD_CNFG, pad);
            mmio::write16(self.base + PHY_DATAPAD_CNFG, pad);
            mmio::write16(self.base + PHY_CLKPAD_CNFG, PHY_SLEW_2);
            if self.slot.emmc {
                mmio::write16(self.base + PHY_STBPAD_CNFG, PHY_SLEW_2 | PHY_RXSEL_1);
            }
            time::udelay(2000);
            mmio::write16(self.base + PHY_RSTNPAD_CNFG, pad);
            mmio::write32(self.base + PHY_CNFG, drive | PHY_RSTN);
            if !self.slot.emmc {
                mmio::write8(self.base + PHY_SMPLDL_CNFG, PHY_SMPLDL_DEFAULT);
            }
            mmio::write8(self.base + PHY_SDCLKDL_CNFG, PHY_UPDATE_DELAY_CODE);
            mmio::write8(self.base + PHY_SDCLKDL_DC, self.slot.delay_code);
            mmio::write8(self.base + PHY_SDCLKDL_CNFG, 0);
        }
        if clock_was_on {
            self.card_clock_on();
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
        // The divider field divides the CRG's 416 or 400 MHz parent, that is
        // twice `source`.
        let mut div = 1;
        while div < CORE_CLK_DIVIDER_MASK / 2 && source / div > hz {
            div += 1;
        }
        let divide = div * 2;
        let at = self.crg + self.slot.crg_core_clock;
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
        source / div
    }

    fn read8(&self, register: usize) -> u8 {
        // SAFETY: `base` maps the controller for the driver's lifetime.
        unsafe { mmio::read8(self.base + register) }
    }

    fn write8(&self, register: usize, value: u8) {
        // SAFETY: As in `read8`.
        unsafe { mmio::write8(self.base + register, value) }
    }

    fn read16(&self, register: usize) -> u16 {
        // SAFETY: As in `read8`.
        unsafe { mmio::read16(self.base + register) }
    }

    fn write16(&self, register: usize, value: u16) {
        // SAFETY: As in `read8`.
        unsafe { mmio::write16(self.base + register, value) }
    }

    fn read32(&self, register: usize) -> u32 {
        // SAFETY: As in `read8`.
        unsafe { mmio::read32(self.base + register) }
    }

    fn card_clock_enabled(&self) -> bool {
        self.read16(CLOCK_CONTROL) & CLOCK_CARD_ENABLE != 0
    }

    /// Start the card clock as the vendor's enable_card_clk does.
    fn card_clock_on(&self) {
        let clock = self.read16(CLOCK_CONTROL) | CLOCK_INTERNAL_ENABLE;
        self.write16(CLOCK_CONTROL, clock);
        let deadline = time::current_time() + 150_000;
        while self.read16(CLOCK_CONTROL) & CLOCK_INTERNAL_STABLE == 0
            && time::current_time() < deadline
        {
            core::hint::spin_loop();
        }
        self.write16(
            CLOCK_CONTROL,
            self.read16(CLOCK_CONTROL) | CLOCK_CARD_ENABLE,
        );
        time::udelay(1000);
    }

    /// DAT[3:0] levels from PRESENT_STATE.
    fn data_levels(&self) -> u32 {
        self.read32(PRESENT_STATE) >> DAT_LEVEL_SHIFT & 0xf
    }

    /// One CMD19; `true` if the card returned the tuning pattern.
    fn tune_once(&mut self) -> bool {
        use scarlet::device::mmc::MmcHost as _;
        let mut block = [0u8; 64];
        let reply = self.host.send_command(
            scarlet::device::mmc::MmcCommand::new(19, 0, scarlet::device::mmc::MmcResponseType::R1),
            Some(scarlet::device::mmc::MmcData::Read(&mut block)),
        );
        reply.is_ok() && block == TUNING_PATTERN
    }

    /// Sweep 0..=0x7f with `apply`, and return the middle of the widest run
    /// that passes the tuning check, and that run's width.
    fn sweep(&mut self, apply: fn(&Self, u8), deadline: u64) -> Option<(u8, u32)> {
        let mut best: Option<(u8, u32)> = None;
        let mut open: Option<u8> = None;
        for step in 0..=0x7fu8 {
            if time::current_time() > deadline {
                break;
            }
            apply(self, step);
            let pass = self.tune_once();
            if !pass {
                time::udelay(200);
            }
            if pass && open.is_none() {
                open = Some(step);
            }
            if let Some(first) = open
                && (!pass || step == 0x7f)
            {
                open = None;
                let last = if pass { step } else { step - 1 };
                let width = u32::from(last - first);
                if best.is_none_or(|(_, widest)| width > widest) {
                    best = Some((first + (last - first) / 2, width));
                }
                if width > TUNING_WINDOW_ENOUGH {
                    break;
                }
            }
        }
        best
    }

    fn set_delay_code(&self, code: u8) {
        self.card_clock_off();
        self.write8(PHY_SDCLKDL_CNFG, PHY_UPDATE_DELAY_CODE);
        self.write8(PHY_SDCLKDL_DC, code);
        self.write8(PHY_SDCLKDL_CNFG, 0);
        self.card_clock_on();
        time::udelay(2000);
    }

    fn set_sample_phase(&self, phase: u8) {
        self.card_clock_off();
        self.write16(AT_STAT, u16::from(phase));
        self.card_clock_on();
    }

    /// Put back the untuned delay and phase.
    fn untune(&self) {
        self.set_delay_code(self.slot.delay_code);
        self.set_sample_phase(0);
    }
}

impl scarlet::device::mmc::MmcHost for Wrapped {
    fn reset(&mut self) -> scarlet::device::mmc::MmcResult<()> {
        self.host.reset()?;
        // Back to untuned 3.3 V signalling. The power control register does
        // not reach the card's supply on this board, so a card the firmware
        // left at 1.8 V stays there; the card layer notices that.
        let control = self.read16(HOST_CONTROL2);
        self.write16(
            HOST_CONTROL2,
            control
                & !(HOST_CONTROL2_1V8
                    | HOST_CONTROL2_EXECUTE_TUNING
                    | HOST_CONTROL2_TUNED_CLOCK
                    | HOST_CONTROL2_UHS_MODE),
        );
        // SAFETY: AT_CTRL is a controller register inside the mapping.
        let at_ctrl = unsafe { mmio::read32(self.base + AT_CTRL) };
        // SAFETY: As above.
        unsafe { mmio::write32(self.base + AT_CTRL, at_ctrl & !AT_CTRL_SW_TUNE) };
        self.write16(AT_STAT, 0);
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
        let clock_was_on = self.card_clock_enabled();
        self.card_clock_off();
        let result = self.host.set_timing(timing);
        if clock_was_on {
            self.card_clock_on();
        }
        result
    }
    fn sd_uhs_modes(&self) -> u8 {
        if self.slot.emmc {
            return 0;
        }
        let caps = self.uhs_caps;
        let mut modes = 0b0011;
        if caps & 1 != 0 {
            modes |= 1 << 2;
        }
        if caps & 2 != 0 {
            modes |= 1 << 3;
        }
        modes & UHS_MODES
    }
    fn switch_signal_voltage_1v8(&mut self) -> scarlet::device::mmc::MmcResult<()> {
        use scarlet::device::mmc::MmcError;
        time::udelay(1000);
        if self.data_levels() != 0 {
            return Err(MmcError::Response);
        }
        self.card_clock_off();
        let started = time::current_time();
        self.write16(
            HOST_CONTROL2,
            self.read16(HOST_CONTROL2) | HOST_CONTROL2_1V8,
        );
        self.configure_phy();
        time::udelay(5_000);
        if self.read16(HOST_CONTROL2) & HOST_CONTROL2_1V8 == 0 {
            return Err(MmcError::Unsupported);
        }
        let waited = time::current_time() - started;
        if waited < 10_000 {
            time::udelay(10_000 - waited);
        }
        self.card_clock_on();
        time::udelay(1000);
        if self.data_levels() != 0xf {
            println!(
                "[eic7700-sdhci] DAT lines {:#x} after the 1.8 V switch",
                self.data_levels()
            );
            return Err(MmcError::Response);
        }
        Ok(())
    }
    fn set_signal_voltage_1v8(&mut self) -> scarlet::device::mmc::MmcResult<()> {
        self.card_clock_off();
        self.write16(
            HOST_CONTROL2,
            self.read16(HOST_CONTROL2) | HOST_CONTROL2_1V8,
        );
        self.configure_phy();
        time::udelay(5_000);
        if self.read16(HOST_CONTROL2) & HOST_CONTROL2_1V8 == 0 {
            return Err(scarlet::device::mmc::MmcError::Unsupported);
        }
        self.card_clock_on();
        println!("[eic7700-sdhci] the card was already at 1.8 V; host switched to match");
        Ok(())
    }
    fn execute_sd_tuning(&mut self) -> scarlet::device::mmc::MmcResult<()> {
        let started = time::current_time();
        let deadline = started + TUNING_BUDGET_US;
        self.card_clock_off();
        self.write16(
            HOST_CONTROL2,
            self.read16(HOST_CONTROL2) & !HOST_CONTROL2_TUNED_CLOCK,
        );
        // SAFETY: AT_CTRL is a controller register inside the mapping.
        unsafe {
            let at_ctrl = mmio::read32(self.base + AT_CTRL);
            mmio::write32(self.base + AT_CTRL, at_ctrl | AT_CTRL_SW_TUNE);
        }
        self.write16(AT_STAT, 0);
        self.card_clock_on();
        let Some((delay, delay_width)) = self.sweep(Self::set_delay_code, deadline) else {
            self.untune();
            println!("[eic7700-sdhci] tuning: no delay code passes");
            return Err(scarlet::device::mmc::MmcError::Timeout);
        };
        self.set_delay_code(delay);
        let Some((phase, phase_width)) = self.sweep(Self::set_sample_phase, deadline) else {
            self.untune();
            println!("[eic7700-sdhci] tuning: no sample phase passes");
            return Err(scarlet::device::mmc::MmcError::Timeout);
        };
        self.set_sample_phase(phase);
        if !self.tune_once() {
            self.untune();
            println!("[eic7700-sdhci] tuning: the chosen point fails");
            return Err(scarlet::device::mmc::MmcError::Timeout);
        }
        println!(
            "[eic7700-sdhci] tuned: delay {:#x} (window {}), phase {:#x} (window {}) in {} ms",
            delay,
            delay_width,
            phase,
            phase_width,
            (time::current_time() - started) / 1000
        );
        Ok(())
    }
    fn card_present(&self) -> bool {
        true
    }
    fn is_removable(&self) -> bool {
        !self.slot.emmc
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
