#![no_std]

//! ESWIN EIC7700 DWC3 binding for the USB host port.
//!
//! The wrapper's registers reset the controller and its PHYs; the inner
//! controller is an xHCI whose registers the generic Scarlet driver reads.
//! Only the host port is bound. The peripheral port keeps its firmware state.

extern crate alloc;

use alloc::{boxed::Box, vec};
use scarlet::device::DeviceInfo;

use scarlet::{
    arch::mmio,
    device::{
        manager::{DeviceManager, DriverPriority},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, PlatformProbeOptions,
            resource::PlatformDeviceResourceType,
        },
    },
    drivers::usb::xhci::bind_xhci_mmio,
    println, vm,
};

/// The wrapper registers its drivers peek at while probing.
const RESET_ISR: usize = 0x83c + 0x800;
const USB0_RESET_ISR: usize = 0x83c;
const USB1_RESET_ISR: usize = 0x93c;

fn register(base: u64) -> usize {
    if base & 0x1000 != 0 {
        USB1_RESET_ISR
    } else {
        USB0_RESET_ISR
    }
}

fn probe(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let memory = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("eic7700-dwc3: no memory resource")?;
    let size = memory.size()?;
    let start = memory.start;
    if size < 0x10000 {
        return Err("eic7700-dwc3: registers do not fit the memory resource");
    }
    let mode = device
        .property("dr-mode")
        .and_then(|property| property.as_str())
        .unwrap_or("");
    if mode != "host" {
        println!(
            "[eic7700-dwc3] {}: not a host port ({}), leaving it alone",
            device_name(device),
            mode
        );
        return Ok(());
    }
    let base = vm::ioremap(start, size)?;
    // SAFETY: `base` is a permanent mapping, which the check above sized to
    // the wrapper and inner controller.
    let isr = unsafe { mmio::read32(base + register(start)) };
    println!(
        "[eic7700-dwc3] {}: controller interrupt status {:#x}",
        device_name(device),
        isr
    );
    let interrupt = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::IRQ)
        .ok_or("eic7700-dwc3: no interrupt")?;
    let interrupt_id = scarlet::interrupt::resolve_platform_irq(interrupt)
        .map_err(|_| "eic7700-dwc3: cannot resolve the interrupt")?;
    bind_xhci_mmio(
        base,
        Some(interrupt_id),
        scarlet::device::iommu::DmaContext::direct(),
    )
    .map_err(|_| "eic7700-dwc3: xHCI binding failed")?;
    Ok(())
}

fn device_name(device: &PlatformDeviceInfo) -> &str {
    device.name()
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-dwc3: the host controller is permanent")
}

fn register_driver() {
    let options = PlatformProbeOptions {
        deassert_resets: true,
        resolve_iommu: false,
        resolve_dma: false,
    };
    let driver =
        PlatformDeviceDriver::new("eic7700-dwc3", probe, remove, vec!["eswin,eic7700-dwc3"])
            .with_probe_options(options);
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
}

scarlet::driver_initcall!(register_driver);

#[used]
static SCARLET_DRIVER_EIC7700_DWC3_ANCHOR: fn() = force_link;

/// Keeps the driver's initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
