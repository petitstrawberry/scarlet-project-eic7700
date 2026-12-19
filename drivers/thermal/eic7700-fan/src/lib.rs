#![no_std]

//! Temperature-controlled fan of the EIC7700: the PVT sensors, the PWM that
//! drives the fan and the counter that times its tachometer.
//!
//! The fan node names its PWM and its sensors by phandle. Its probe waits for
//! both and then hands them to the kernel's thermal policy. Until then the fan
//! keeps the speed the firmware left, which is full speed on the HiFive
//! Premier P550.

extern crate alloc;

use alloc::{boxed::Box, collections::BTreeMap, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicU32, Ordering};

use scarlet::{
    arch::mmio,
    device::{
        DeviceInfo,
        clk::ClkHandle,
        manager::{DeviceManager, DriverPriority, probe_defer},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, resource::PlatformDeviceResourceType,
        },
        thermal::{
            self, ContinuousCoolingCurve, CoolingDevice, CoolingPoint, CoolingPolicy,
            ThermalFilter, ThermalSensor, ThermalZoneRegistration,
        },
    },
    sync::IrqSpinLock,
    time,
};

#[derive(Clone, Copy)]
struct Registers {
    base: usize,
}

impl Registers {
    /// Map the device's registers, which must reach up to `needed` bytes.
    fn map(device: &PlatformDeviceInfo, needed: usize) -> Result<Self, &'static str> {
        let memory = device
            .get_resources()
            .iter()
            .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
            .ok_or("eic7700-fan: no memory resource")?;
        let size = memory.size()?;
        if size < needed {
            return Err("eic7700-fan: registers do not fit the memory resource");
        }
        Ok(Self {
            base: scarlet::vm::ioremap(memory.start, size)?,
        })
    }

    fn read(self, register: usize) -> u32 {
        // SAFETY: `base` is a permanent mapping, which `map` checked to hold
        // every register its driver names.
        unsafe { mmio::read32(self.base + register) }
    }

    fn write(self, register: usize, value: u32) {
        // SAFETY: As in `read`.
        unsafe { mmio::write32(self.base + register, value) }
    }
}

/// Process, voltage and temperature sensor, used for its temperature alone.
mod pvt {
    pub const TRIM: usize = 0x04;
    pub const MODE: usize = 0x08;
    pub const MODE_TEMPERATURE: u32 = 0;
    pub const ENABLE: usize = 0x0c;
    pub const INTERRUPT: usize = 0x10;
    pub const INTERRUPT_VALID: u32 = 1 << 0;
    pub const INTERRUPT_CLEAR: u32 = 1 << 1;
    pub const DATA: usize = 0x14;
    pub const DATA_MASK: u32 = 0x3ff;

    pub const REGISTERS_END: usize = DATA + 4;
    /// Over ten times the 333 us a sample takes.
    pub const TIMEOUT_US: u64 = 5_000;
}

struct Pvt {
    registers: Registers,
}

/// Convert a sample to millidegrees Celsius, with the polynomial of Linux's
/// eic7700-pvt driver. It holds for samples of 27 (-40 C) to 771 (125 C).
const fn sample_to_millicelsius(sample: u32) -> Option<i32> {
    if sample < 27 || sample > 771 {
        return None;
    }
    let n = sample as i64;
    // Coefficients in units of 10^-12 millidegrees.
    let scaled = -18_439 * n * n * n * n + 80_705_000 * n * n * n - 185_010_000_000 * n * n
        + 328_430_000_000_000 * n
        - 48_690_000_000_000_000;
    Some((scaled / 1_000_000_000_000) as i32)
}

const _: () = {
    let (Some(low), Some(high)) = (sample_to_millicelsius(27), sample_to_millicelsius(771)) else {
        panic!("the sensor's range is rejected");
    };
    assert!(low > -41_000 && low < -39_000);
    assert!(high > 124_000 && high < 126_000);
};

impl Pvt {
    /// Run one conversion. The probe and then the one zone that owns the sensor
    /// are its only callers, so conversions never overlap.
    fn read_millicelsius(&self) -> Result<i32, &'static str> {
        let registers = self.registers;
        registers.write(pvt::ENABLE, 0);
        registers.write(pvt::INTERRUPT, pvt::INTERRUPT_CLEAR);
        registers.write(pvt::MODE, pvt::MODE_TEMPERATURE);
        registers.write(pvt::ENABLE, 1);

        let start = time::current_time();
        let valid = loop {
            if registers.read(pvt::INTERRUPT) & pvt::INTERRUPT_VALID != 0 {
                break true;
            }
            if time::current_time() - start > pvt::TIMEOUT_US {
                break false;
            }
            core::hint::spin_loop();
        };
        let sample = registers.read(pvt::DATA) & pvt::DATA_MASK;
        registers.write(pvt::INTERRUPT, pvt::INTERRUPT_CLEAR);
        registers.write(pvt::ENABLE, 0);

        if !valid {
            return Err("PVT conversion timed out");
        }
        sample_to_millicelsius(sample).ok_or("PVT sample out of range")
    }
}

/// The DesignWare timers that generate the PWM outputs.
mod pwm {
    pub const CHANNELS: usize = 3;
    /// Clocks the output is low, less one.
    pub const fn low(channel: usize) -> usize {
        channel * 0x14
    }
    pub const fn control(channel: usize) -> usize {
        channel * 0x14 + 0x08
    }
    /// Clocks the output is high, less one.
    pub const fn high(channel: usize) -> usize {
        channel * 4 + 0xb0
    }
    pub const ENABLE: u32 = 1 << 0;
    pub const USER_COUNT: u32 = 1 << 1;
    pub const INTERRUPT_MASKED: u32 = 1 << 2;
    pub const PWM: u32 = 1 << 3;

    pub const REGISTERS_END: usize = high(CHANNELS - 1) + 4;
}

struct Pwm {
    registers: Registers,
    clock: ClkHandle,
}

/// Cooling states are sixteenths of the PWM period.
const FULL_SPEED: u32 = 16;

struct Fan {
    pwm: Arc<Pwm>,
    channel: usize,
    /// Clocks in one PWM period.
    period: u32,
    state: AtomicU32,
}

impl CoolingDevice for Fan {
    fn name(&self) -> &'static str {
        "eic7700-fan"
    }

    fn max_state(&self) -> u32 {
        FULL_SPEED
    }

    fn set_state(&self, state: u32) -> Result<(), &'static str> {
        // The timer cannot hold either level for a whole period.
        let high = (self.period / FULL_SPEED * state.min(FULL_SPEED)).clamp(1, self.period - 1);
        let low = self.period - high;

        let registers = self.pwm.registers;
        let control = pwm::USER_COUNT | pwm::INTERRUPT_MASKED | pwm::PWM;
        registers.write(pwm::control(self.channel), control);
        registers.write(pwm::low(self.channel), low - 1);
        registers.write(pwm::high(self.channel), high - 1);
        registers.write(pwm::control(self.channel), control | pwm::ENABLE);
        if registers.read(pwm::high(self.channel)) != high - 1 {
            return Err("PWM registers do not hold their values");
        }
        self.state.store(state, Ordering::Relaxed);
        Ok(())
    }
}

/// Counter that times one period of the fan's tachometer signal.
mod tachometer {
    pub const CONTROL: usize = 0x0;
    pub const ENABLE: u32 = 1 << 0;
    pub const DONE: u32 = 1 << 1;
    pub const CLEAR: u32 = 1 << 2;
    pub const BLOCKED: u32 = 1 << 3;
    pub const COUNT: usize = 0x4;

    pub const REGISTERS_END: usize = COUNT + 4;
}

struct Tachometer {
    registers: Registers,
    clock_hz: u64,
    pulses_per_revolution: u64,
}

impl Tachometer {
    fn start(&self) {
        // Clearing the last result and starting a measurement are two writes,
        // as in SiFive's driver.
        self.registers
            .write(tachometer::CONTROL, tachometer::ENABLE | tachometer::CLEAR);
        self.registers
            .write(tachometer::CONTROL, tachometer::ENABLE);
    }

    /// The speed measured since the last call, and start the next measurement.
    fn take_rpm(&self) -> Option<u64> {
        let status = self.registers.read(tachometer::CONTROL);
        let count = u64::from(self.registers.read(tachometer::COUNT));
        if status & tachometer::DONE == 0 {
            return None;
        }
        self.start();
        if status & tachometer::BLOCKED != 0 || count == 0 {
            return Some(0);
        }
        Some(60 * self.clock_hz / (self.pulses_per_revolution * count))
    }
}

/// The hottest of the sensors, which the fan follows.
struct Hottest {
    sensors: Vec<Arc<Pvt>>,
    fan: Arc<Fan>,
    tachometer: Tachometer,
    samples: AtomicU32,
}

impl ThermalSensor for Hottest {
    fn name(&self) -> &'static str {
        "hottest"
    }

    fn read_millicelsius(&self) -> Result<i32, &'static str> {
        // The policy samples once a second, so a measurement started by one
        // sample is complete by the next. Report one, once the fan has settled.
        let rpm = self.tachometer.take_rpm();
        let sample = self.samples.fetch_add(1, Ordering::Relaxed);
        if sample == 5 {
            let state = self.fan.state.load(Ordering::Relaxed);
            match rpm {
                Some(rpm) => {
                    scarlet::println!("[eic7700-fan] speed {}/{}, {} rpm", state, FULL_SPEED, rpm)
                }
                None => scarlet::println!(
                    "[eic7700-fan] speed {}/{}, no tachometer signal (control {:#x}, count {})",
                    state,
                    FULL_SPEED,
                    self.tachometer.registers.read(tachometer::CONTROL),
                    self.tachometer.registers.read(tachometer::COUNT)
                ),
            }
        }

        let mut hottest = i32::MIN;
        for sensor in &self.sensors {
            hottest = hottest.max(sensor.read_millicelsius()?);
        }
        Ok(hottest)
    }
}

/// Probed PWMs and sensors, by device tree phandle.
static PWMS: IrqSpinLock<BTreeMap<u32, Arc<Pwm>>> = IrqSpinLock::new(BTreeMap::new());
static SENSORS: IrqSpinLock<BTreeMap<u32, Arc<Pvt>>> = IrqSpinLock::new(BTreeMap::new());

fn phandle(device: &PlatformDeviceInfo) -> Result<u32, &'static str> {
    device
        .property("phandle")
        .and_then(|property| property.as_usize())
        .and_then(|phandle| u32::try_from(phandle).ok())
        .ok_or("eic7700-fan: no phandle")
}

/// The cells of a property.
fn cells(device: &PlatformDeviceInfo, name: &str) -> Result<Vec<u32>, &'static str> {
    let value = device
        .property(name)
        .ok_or("eic7700-fan: missing property")?
        .value();
    let (cells, rest) = value.as_chunks::<4>();
    if !rest.is_empty() {
        return Err("eic7700-fan: malformed property");
    }
    Ok(cells.iter().map(|cell| u32::from_be_bytes(*cell)).collect())
}

/// Turn on the device's clock at `index`.
fn enable_clock(device: &PlatformDeviceInfo, index: usize) -> Result<ClkHandle, &'static str> {
    let clock = DeviceManager::get_manager().resolve_clk_by_index(device, index)?;
    clock
        .prepare_enable()
        .map_err(|_| "eic7700-fan: failed to enable a clock")?;
    Ok(clock)
}

fn probe_pvt(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let phandle = phandle(device)?;
    enable_clock(device, 0)?;
    enable_clock(device, 1)?;
    let sensor = Pvt {
        registers: Registers::map(device, pvt::REGISTERS_END)?,
    };
    let trim = sensor.registers.read(pvt::TRIM);
    match sensor.read_millicelsius() {
        Ok(temperature) => scarlet::println!(
            "[eic7700-fan] {}: {} mC, trim {:#x}",
            device.name(),
            temperature,
            trim
        ),
        // The policy runs the fan at full speed while a sensor fails.
        Err(error) => scarlet::println!("[eic7700-fan] {}: {}", device.name(), error),
    }
    SENSORS.lock().insert(phandle, Arc::new(sensor));
    Ok(())
}

fn probe_pwm(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let phandle = phandle(device)?;
    let clock = enable_clock(device, 0)?;
    let registers = Registers::map(device, pwm::REGISTERS_END)?;
    let pwm = Pwm { registers, clock };
    PWMS.lock().insert(phandle, Arc::new(pwm));
    Ok(())
}

fn probe_fan(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let &[pwm_phandle, channel, period_ns] = cells(device, "pwms")?.as_slice() else {
        return Err("eic7700-fan: malformed pwms");
    };
    let channel = channel as usize;
    if channel >= pwm::CHANNELS {
        return Err("eic7700-fan: no such PWM channel");
    }
    let Some(pwm) = PWMS.lock().get(&pwm_phandle).cloned() else {
        return probe_defer();
    };
    let mut sensors = Vec::new();
    for phandle in cells(device, "thermal-sensors")? {
        let Some(sensor) = SENSORS.lock().get(&phandle).cloned() else {
            return probe_defer();
        };
        sensors.push(sensor);
    }
    let pulses_per_revolution = device
        .property("pulses-per-revolution")
        .and_then(|property| property.as_usize())
        .filter(|pulses| *pulses != 0)
        .ok_or("eic7700-fan: malformed pulses-per-revolution")?
        as u64;

    let tachometer = Tachometer {
        clock_hz: enable_clock(device, 0)?.rate(),
        registers: Registers::map(device, tachometer::REGISTERS_END)?,
        pulses_per_revolution,
    };

    let pwm_hz = pwm.clock.rate();
    let period = u32::try_from(pwm_hz * u64::from(period_ns) / 1_000_000_000)
        .ok()
        .filter(|period| *period >= FULL_SPEED)
        .ok_or("eic7700-fan: PWM period out of range")?;
    scarlet::println!(
        "[eic7700-fan] PWM at {} Hz, period {}; firmware left control {:#x}, low {}, high {}",
        pwm_hz,
        period,
        pwm.registers.read(pwm::control(channel)),
        pwm.registers.read(pwm::low(channel)),
        pwm.registers.read(pwm::high(channel)),
    );

    let fan = Arc::new(Fan {
        pwm,
        channel,
        period,
        state: AtomicU32::new(FULL_SPEED),
    });
    tachometer.start();
    thermal::register_zone(ThermalZoneRegistration {
        name: "eic7700",
        sensors: vec![Arc::new(Hottest {
            sensors,
            fan: fan.clone(),
            tachometer,
            samples: AtomicU32::new(0),
        })],
        coolers: vec![CoolingPolicy {
            device: fan,
            initial_state: FULL_SPEED,
            baseline_state: CURVE[0].cooling_state,
            fail_safe_state: FULL_SPEED,
            trips: vec![],
            continuous: Some(ContinuousCoolingCurve {
                points: CURVE.to_vec(),
                turn_on_mc: CURVE[0].temperature_mc,
                turn_off_mc: CURVE[0].temperature_mc,
                // Follows a change of five degrees at once and smooths
                // smaller ones, so the speed does not hunt.
                filter: ThermalFilter {
                    sta_gain: 2,
                    sta_divisor: 10,
                    iir_min: 10,
                    iir_max: 1000,
                    iir_gain_divisor: 1000,
                    iir_power: 7,
                    rising_width_mc: 5_000,
                    falling_width_mc: 15_000,
                },
            }),
        }],
    })
}

const fn point(temperature_mc: i32, cooling_state: u32) -> CoolingPoint {
    CoolingPoint {
        temperature_mc,
        cooling_state,
    }
}

/// Fan speed by temperature. The fan never stops, and reaches full speed well
/// under the 105 C the chip may work at: an untrimmed sensor is only good to
/// six degrees, and the filter can trail by five.
const CURVE: [CoolingPoint; 4] = [
    point(45_000, 4),
    point(60_000, 6),
    point(75_000, 11),
    point(85_000, FULL_SPEED),
];

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-fan: the thermal policy uses the device")
}

fn register_drivers() {
    let drivers = vec![
        PlatformDeviceDriver::new("eic7700-pvt", probe_pvt, remove, vec!["eswin,eic7700-pvt"]),
        PlatformDeviceDriver::new("eic7700-pwm", probe_pwm, remove, vec!["eswin,pwm-eswin"]),
        PlatformDeviceDriver::new("eic7700-fan", probe_fan, remove, vec!["eswin-fan-control"]),
    ];
    for driver in drivers {
        DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
    }
}

scarlet::driver_initcall!(register_drivers);

#[used]
static SCARLET_DRIVER_EIC7700_FAN_ANCHOR: fn() = force_link;

/// Keeps the drivers' initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
