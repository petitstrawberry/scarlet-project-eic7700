#![no_std]

//! RTL8211F Gigabit Ethernet PHY.
//!
//! Registered for completeness; the MAC driver talks to the PHY through its
//! own MDIO bus, so nothing here is used yet.

extern crate alloc;

use alloc::{boxed::Box, vec};

use scarlet::device::{
    manager::{DeviceManager, DriverPriority},
    phy::{Phy, PhyError, PhyMode},
    platform::{PlatformDeviceDriver, PlatformDeviceInfo},
};

struct Rtl8211f;

impl Phy for Rtl8211f {
    fn name(&self) -> &'static str {
        "rtl8211f"
    }
    fn power_on(&self) -> Result<(), PhyError> {
        Ok(())
    }
    fn power_off(&self) -> Result<(), PhyError> {
        Ok(())
    }
    fn reset(&self) -> Result<(), PhyError> {
        Ok(())
    }
    fn set_mode(&self, _mode: PhyMode) -> Result<(), PhyError> {
        Ok(())
    }
    fn get_mode(&self) -> Option<PhyMode> {
        None
    }
}

fn probe(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Ok(())
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Ok(())
}

fn register_driver() {
    let driver =
        PlatformDeviceDriver::new("rtl8211f", probe, remove, vec!["ethernet-phy-id001c.c916"]);
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
    let _ = vec![0u8];
}

scarlet::driver_initcall!(register_driver);

#[used]
static SCARLET_DRIVER_RTL8211F_ANCHOR: fn() = force_link;

#[inline(never)]
pub fn force_link() {}
