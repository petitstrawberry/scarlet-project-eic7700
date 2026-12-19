#![no_std]

//! Clock gates and resets of the EIC7700's clock and reset generator.
//!
//! The two devices follow Linux's `eswin,eic7700-clock` and
//! `eswin,eic7700-reset` bindings, including their one-cell identifiers. Only
//! the lines some driver here uses are listed; the rest stay as the firmware
//! left them, and asking for one is an error.

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec, vec::Vec};

use scarlet::{
    arch::mmio,
    device::{
        clk::{Clk, ClkError, ClkHandle, ClkProvider},
        manager::{DeviceManager, DriverPriority},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, resource::PlatformDeviceResourceType,
        },
        reset::ResetController,
    },
    sync::IrqSpinLock,
    time,
};

const XTAL_HZ: u64 = 24_000_000;
const SPLL0_FOUT3_HZ: u64 = 400_000_000;

const LSP_CLK_EN0: usize = 0x200;
const LSP_CLK_EN1: usize = 0x204;
const SYSCFG_CLK_CTRL: usize = 0x20c;
const SYSCFG_CLK_SEL_XTAL: u32 = 1 << 0;

#[derive(Clone, Copy)]
enum Rate {
    /// The system configuration clock, which the low-speed buses run on.
    SysCfg,
    /// The crystal over 20.
    Pvt,
}

struct GateInfo {
    id: u32,
    name: &'static str,
    register: usize,
    bit: u32,
    rate: Rate,
}

const fn gate(id: u32, name: &'static str, register: usize, bit: u32, rate: Rate) -> GateInfo {
    GateInfo {
        id,
        name,
        register,
        bit,
        rate,
    }
}

const GATES: &[GateInfo] = &[
    gate(234, "lsp-pvt-pclk", LSP_CLK_EN0, 1, Rate::SysCfg),
    gate(242, "lsp-timer-pclk", LSP_CLK_EN0, 25, Rate::SysCfg),
    gate(243, "lsp-fan-pclk", LSP_CLK_EN0, 0, Rate::SysCfg),
    gate(244, "pvt0-clk", LSP_CLK_EN1, 16, Rate::Pvt),
    gate(245, "pvt1-clk", LSP_CLK_EN1, 17, Rate::Pvt),
];

/// A register block whose words several lines share.
struct Block {
    base: usize,
    lock: IrqSpinLock<()>,
}

impl Block {
    fn read(&self, register: usize) -> u32 {
        // SAFETY: `base` is a permanent mapping, which `map` checked to hold
        // every register this driver names.
        unsafe { mmio::read32(self.base + register) }
    }

    fn set_bit(&self, register: usize, bit: u32, on: bool) {
        let _guard = self.lock.lock();
        let old = self.read(register);
        let new = if on {
            old | 1 << bit
        } else {
            old & !(1 << bit)
        };
        // SAFETY: As in `read`.
        unsafe { mmio::write32(self.base + register, new) };
        // Read back, so the write has arrived when the caller goes on.
        self.read(register);
    }
}

struct Gate {
    block: Arc<Block>,
    info: &'static GateInfo,
}

impl Clk for Gate {
    fn name(&self) -> &'static str {
        self.info.name
    }

    fn enable(&self) -> Result<(), ClkError> {
        self.block.set_bit(self.info.register, self.info.bit, true);
        Ok(())
    }

    fn disable(&self) {
        self.block.set_bit(self.info.register, self.info.bit, false);
    }

    fn is_enabled(&self) -> bool {
        self.block.read(self.info.register) & 1 << self.info.bit != 0
    }

    fn recalc_rate(&self, _parent_rate: u64) -> u64 {
        match self.info.rate {
            Rate::Pvt => XTAL_HZ / 20,
            Rate::SysCfg => {
                let control = self.block.read(SYSCFG_CLK_CTRL);
                if control & SYSCFG_CLK_SEL_XTAL != 0 {
                    XTAL_HZ
                } else {
                    // Divisors below two divide by two.
                    SPLL0_FOUT3_HZ / u64::from((control >> 4 & 7).max(2))
                }
            }
        }
    }
}

struct Clocks {
    gates: BTreeMap<u32, ClkHandle>,
}

impl ClkProvider for Clocks {
    fn name(&self) -> &'static str {
        "eic7700-clock"
    }

    fn clock_cells(&self) -> usize {
        1
    }

    fn get_clk(&self, spec: &[u32]) -> Result<ClkHandle, ClkError> {
        let &[id] = spec else {
            return Err(ClkError::InvalidSpecifier);
        };
        self.gates.get(&id).cloned().ok_or(ClkError::ClockNotFound)
    }
}

/// Reset lines as (identifier, register index, bit). A clear bit holds the
/// device in reset.
const RESETS: &[(u32, usize, u32)] = &[
    (110, 10, 0), // fan counter
    (111, 11, 0), // PVT 0
    (112, 11, 1), // PVT 1
    (136, 15, 0), // PWM
];

const RESET_REGISTERS: usize = 0x100;

struct Resets {
    block: Block,
}

impl Resets {
    fn set(&self, spec: &[u32], released: bool) -> Result<(), &'static str> {
        let (_, index, bit) = RESETS
            .iter()
            .find(|(id, _, _)| spec == [*id])
            .ok_or("eic7700-reset: unknown reset line")?;
        self.block
            .set_bit(RESET_REGISTERS + index * 4, *bit, released);
        Ok(())
    }
}

impl ResetController for Resets {
    fn name(&self) -> &'static str {
        "eic7700-reset"
    }

    fn reset_cells(&self) -> usize {
        1
    }

    fn assert_reset(&self, spec: &[u32]) -> Result<(), &'static str> {
        self.set(spec, false)
    }

    fn deassert_reset(&self, spec: &[u32]) -> Result<(), &'static str> {
        self.set(spec, true)
    }

    fn reset(&self, spec: &[u32]) -> Result<(), &'static str> {
        self.assert_reset(spec)?;
        time::udelay(10);
        self.deassert_reset(spec)
    }
}

/// Map the device's registers, and return them with its phandle.
fn map(device: &PlatformDeviceInfo, needed: usize) -> Result<(Block, u32), &'static str> {
    let phandle = device
        .property("phandle")
        .and_then(|property| property.as_usize())
        .and_then(|phandle| u32::try_from(phandle).ok())
        .ok_or("eic7700-crg: no phandle")?;
    let memory = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("eic7700-crg: no memory resource")?;
    let size = memory.size()?;
    if size < needed {
        return Err("eic7700-crg: registers do not fit the memory resource");
    }
    let block = Block {
        base: scarlet::vm::ioremap(memory.start, size)?,
        lock: IrqSpinLock::new(()),
    };
    Ok((block, phandle))
}

fn probe_clock(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let (block, phandle) = map(device, SYSCFG_CLK_CTRL + 4)?;
    let block = Arc::new(block);
    let gates = GATES
        .iter()
        .map(|info| {
            let block = block.clone();
            (info.id, ClkHandle::new(Arc::new(Gate { block, info })))
        })
        .collect();
    DeviceManager::get_manager().register_clk_provider(phandle, Arc::new(Clocks { gates }));
    Ok(())
}

fn probe_reset(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let last = RESETS.iter().map(|(_, index, _)| *index).max().unwrap_or(0);
    let (block, phandle) = map(device, RESET_REGISTERS + (last + 1) * 4)?;
    DeviceManager::get_manager().register_reset_controller(phandle, Arc::new(Resets { block }));
    Ok(())
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-crg: other devices depend on it")
}

fn register_drivers() {
    let drivers: Vec<_> = vec![
        PlatformDeviceDriver::new(
            "eic7700-clock",
            probe_clock,
            remove,
            vec!["eswin,eic7700-clock"],
        ),
        PlatformDeviceDriver::new(
            "eic7700-reset",
            probe_reset,
            remove,
            vec!["eswin,eic7700-reset"],
        ),
    ];
    for driver in drivers {
        DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Critical);
    }
}

scarlet::driver_initcall!(register_drivers);

#[used]
static SCARLET_DRIVER_EIC7700_CRG_ANCHOR: fn() = force_link;

/// Keeps the drivers' initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
