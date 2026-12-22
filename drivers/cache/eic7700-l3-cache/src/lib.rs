#![no_std]

//! The EIC7700's level 3 cache, a SiFive composable cache.
//!
//! The firmware hands the cache over with one of its 16 ways enabled, so the
//! 4 MiB cache works as a 256 KiB direct-mapped one. The cache is inclusive:
//! two lines 256 KiB apart evict each other from every level, and a copy
//! between buffers that far apart runs about ten times slower. Enabling every
//! way the configuration register reports fixes that. The ways the firmware
//! left disabled would otherwise serve as scratchpad memory, which nothing on
//! this board uses: OpenSBI and U-Boot run from DRAM.
//!
//! The kernel's own CCache support flushes DMA ranges through the same block;
//! this driver only sets the way count.

extern crate alloc;

use alloc::{boxed::Box, vec};

use scarlet::{
    arch::mmio,
    device::{
        manager::{DeviceManager, DriverPriority},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, PlatformProbeOptions,
            resource::PlatformDeviceResourceType,
        },
    },
    println,
};

const CONFIG: usize = 0x000;
const WAY_ENABLE: usize = 0x008;
const CONFIG_WAYS_SHIFT: u32 = 8;
const CONFIG_WAYS_MASK: u32 = 0xff;

fn probe(info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let registers = info
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("eic7700-l3-cache: no register block")?;
    if registers.size()? < WAY_ENABLE + 4 {
        return Err("eic7700-l3-cache: register block too small");
    }
    let base = scarlet::vm::ioremap(registers.start, WAY_ENABLE + 4)?;
    // SAFETY: `base` maps the cache's configuration registers, which the
    // kernel never unmaps.
    let (ways, enabled) = unsafe {
        let ways = (mmio::read32(base + CONFIG) >> CONFIG_WAYS_SHIFT) & CONFIG_WAYS_MASK;
        (ways, mmio::read32(base + WAY_ENABLE) + 1)
    };
    if ways == 0 {
        return Err("eic7700-l3-cache: the configuration reports no ways");
    }
    if enabled < ways {
        // The way count can only grow; the cache keeps its contents.
        // SAFETY: as above.
        unsafe { mmio::write32(base + WAY_ENABLE, ways - 1) };
    }
    // SAFETY: as above.
    let now = unsafe { mmio::read32(base + WAY_ENABLE) } + 1;
    println!(
        "[eic7700-l3-cache] {} of {} ways enabled (firmware left {})",
        now, ways, enabled
    );
    Ok(())
}

fn remove(_info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-l3-cache: ways cannot be disabled again")
}

fn register() {
    let driver = PlatformDeviceDriver::new(
        "eic7700-l3-cache",
        probe,
        remove,
        vec!["eswin,eic7700-l3-cache"],
    )
    .with_probe_options(PlatformProbeOptions {
        deassert_resets: false,
        resolve_iommu: false,
        resolve_dma: false,
    });
    // Critical, so the cache is whole before the other drivers start.
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Critical);
}

scarlet::driver_initcall!(register);

#[used]
static SCARLET_DRIVER_EIC7700_L3_CACHE_ANCHOR: fn() = force_link;

/// Keeps the initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
