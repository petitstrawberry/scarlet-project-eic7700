#![no_std]

//! Synopsys DesignWare APB UART driver.
//!
//! The register set is a 16550 with a configurable register stride and access
//! width, plus a status register of its own. Two behaviours differ from a
//! 16550 and matter here:
//!
//! - Writing the line control register while the UART is busy raises a "busy
//!   detect" interrupt that only a read of the UART status register clears.
//! - A receive timeout can be raised with an empty FIFO. It stays asserted
//!   until the receive buffer is read.
//!
//! The driver keeps the line settings and baud rate the firmware left, so the
//! console carries on at the rate it already has and no clock is needed.

extern crate alloc;

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec};
use core::any::Any;
use core::sync::atomic::{AtomicPtr, Ordering};

use scarlet::{
    arch::mmio,
    device::{
        Device, DeviceCapability, DeviceInfo, DeviceType,
        char::CharDevice,
        events::{
            DeviceEvent, DeviceEventEmitter, DeviceEventListener, EventCapableDevice, InputEvent,
            InterruptCapableDevice,
        },
        manager::{DeviceManager, DriverPriority},
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, resource::PlatformDeviceResourceType,
        },
    },
    interrupt::{InterruptClaim, InterruptId, InterruptResult},
    object::capability::{
        ControlOps, MemoryMappingInfo, MemoryMappingOps, Selectable,
        selectable::{ReadyInterest, SelectWaitOutcome},
    },
    sync::{IrqRwSpinLock, IrqSpinLock},
};

/// Receive buffer (read) and transmit holding (write) register.
const RBR_THR: usize = 0x00;
/// Interrupt enable register.
const IER: usize = 0x01;
/// Interrupt identification (read) and FIFO control (write) register.
const IIR_FCR: usize = 0x02;
/// Line status register.
const LSR: usize = 0x05;
/// UART status register, DesignWare only.
const USR: usize = 0x1f;

const IER_RX_AVAILABLE: u32 = 1 << 0;

const IIR_ID_MASK: u32 = 0x0f;
const IIR_NONE: u32 = 0x01;
const IIR_BUSY_DETECT: u32 = 0x07;
const IIR_RX_TIMEOUT: u32 = 0x0c;

const FCR_ENABLE: u32 = 1 << 0;

const LSR_DATA_READY: u32 = 1 << 0;
const LSR_BREAK: u32 = 1 << 4;
const LSR_THR_EMPTY: u32 = 1 << 5;

/// Polls of a full transmitter before the panic-path console drops a byte.
const EMERGENCY_TX_RETRY_LIMIT: usize = 1 << 20;

/// Received bytes kept for `read_byte`. A terminal takes its input from the
/// events instead and leaves the buffer unread, so the oldest bytes go first.
const RX_BUFFER_LIMIT: usize = 4096;

/// Register access, as the device tree's `reg-shift` and `reg-io-width` ask.
#[derive(Clone, Copy)]
struct Registers {
    base: usize,
    shift: usize,
    wide: bool,
}

impl Registers {
    fn read(&self, register: usize) -> u32 {
        let address = self.base + (register << self.shift);
        // SAFETY: `base` is the device's permanent mapping, which `probe`
        // checked to hold every register at this stride.
        unsafe {
            if self.wide {
                mmio::read32(address)
            } else {
                u32::from(mmio::read8(address))
            }
        }
    }

    fn write(&self, register: usize, value: u32) {
        let address = self.base + (register << self.shift);
        // SAFETY: As in `read`.
        unsafe {
            if self.wide {
                mmio::write32(address, value)
            } else {
                mmio::write8(address, value as u8)
            }
        }
    }

    fn can_transmit(&self) -> bool {
        self.read(LSR) & LSR_THR_EMPTY != 0
    }
}

/// The registers the panic path writes to: those of the first UART probed.
static EMERGENCY_REGISTERS: AtomicPtr<Registers> = AtomicPtr::new(core::ptr::null_mut());

fn emergency_putc(byte: u8) {
    // SAFETY: The pointer is null or a leaked, immutable `Registers`.
    let Some(registers) = (unsafe { EMERGENCY_REGISTERS.load(Ordering::Acquire).as_ref() }) else {
        return;
    };
    for _ in 0..EMERGENCY_TX_RETRY_LIMIT {
        if registers.can_transmit() {
            registers.write(RBR_THR, u32::from(byte));
            return;
        }
        core::hint::spin_loop();
    }
}

struct DwApbUart {
    registers: Registers,
    interrupt_id: IrqRwSpinLock<Option<InterruptId>>,
    tx_lock: IrqSpinLock<()>,
    rx_buffer: IrqSpinLock<VecDeque<u8>>,
    event_emitter: IrqSpinLock<DeviceEventEmitter>,
}

impl DwApbUart {
    fn new(registers: Registers) -> Self {
        Self {
            registers,
            interrupt_id: IrqRwSpinLock::new(None),
            tx_lock: IrqSpinLock::new(()),
            rx_buffer: IrqSpinLock::new(VecDeque::new()),
            event_emitter: IrqSpinLock::new(DeviceEventEmitter::new()),
        }
    }

    /// Take the UART over from the firmware with its interrupts off.
    fn init(&self) {
        self.registers.write(IER, 0);
        // The lowest receive trigger level; neither FIFO is cleared, so bytes
        // the firmware queued still go out.
        self.registers.write(IIR_FCR, FCR_ENABLE);
    }

    fn enable_receive_interrupt(&self, interrupt_id: InterruptId) {
        self.interrupt_id.write().replace(interrupt_id);
        self.registers.write(IER, IER_RX_AVAILABLE);
    }

    fn transmit(&self, byte: u8) {
        while !self.registers.can_transmit() {
            core::hint::spin_loop();
        }
        self.registers.write(RBR_THR, u32::from(byte));
    }

    fn drain_receiver(&self) {
        while self.registers.read(LSR) & LSR_DATA_READY != 0 {
            let data = self.registers.read(RBR_THR) as u8;
            {
                let mut buffer = self.rx_buffer.lock();
                if buffer.len() == RX_BUFFER_LIMIT {
                    buffer.pop_front();
                }
                buffer.push_back(data);
            }
            self.emit_event(&InputEvent { data });
        }
    }
}

impl Device for DwApbUart {
    fn device_type(&self) -> DeviceType {
        DeviceType::Char
    }

    fn name(&self) -> &'static str {
        "dw-apb-uart"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn as_char_device(&self) -> Option<&dyn CharDevice> {
        Some(self)
    }

    fn capabilities(&self) -> &'static [DeviceCapability] {
        &[DeviceCapability::Serial]
    }

    fn as_event_capable(&self) -> Option<&dyn EventCapableDevice> {
        Some(self)
    }
}

impl CharDevice for DwApbUart {
    fn read_byte(&self) -> Option<u8> {
        self.rx_buffer.lock().pop_front()
    }

    fn write_byte(&self, byte: u8) -> Result<(), &'static str> {
        let _guard = self.tx_lock.lock();
        self.transmit(byte);
        Ok(())
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, &'static str> {
        let _guard = self.tx_lock.lock();
        for &byte in buffer {
            self.transmit(byte);
        }
        Ok(buffer.len())
    }

    fn can_read(&self) -> bool {
        !self.rx_buffer.lock().is_empty()
    }

    fn can_write(&self) -> bool {
        self.registers.can_transmit()
    }
}

impl ControlOps for DwApbUart {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl MemoryMappingOps for DwApbUart {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for UART")
    }

    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {}

    fn on_unmapped(&self, _vaddr: usize, _length: usize) {}

    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for DwApbUart {
    fn wait_until_ready(
        &self,
        _interest: ReadyInterest,
        _trapframe: &mut scarlet::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> SelectWaitOutcome {
        SelectWaitOutcome::Ready
    }
}

impl EventCapableDevice for DwApbUart {
    fn register_event_listener(&self, listener: alloc::sync::Weak<dyn DeviceEventListener>) {
        self.event_emitter.lock().register_listener(listener);
    }

    fn unregister_event_listener(&self, _listener_id: &str) {}

    fn emit_event(&self, event: &dyn DeviceEvent) {
        self.event_emitter.lock().emit(event);
    }
}

impl InterruptCapableDevice for DwApbUart {
    fn handle_interrupt(&self) -> InterruptResult<()> {
        self.claim_interrupt().map(|_| ())
    }

    fn interrupt_id(&self) -> Option<InterruptId> {
        *self.interrupt_id.read()
    }

    fn claim_interrupt(&self) -> InterruptResult<InterruptClaim> {
        match self.registers.read(IIR_FCR) & IIR_ID_MASK {
            IIR_NONE => return Ok(InterruptClaim::NotMine),
            IIR_BUSY_DETECT => {
                self.registers.read(USR);
            }
            IIR_RX_TIMEOUT if self.registers.read(LSR) & (LSR_DATA_READY | LSR_BREAK) == 0 => {
                // Nothing was received; the read only clears the interrupt.
                self.registers.read(RBR_THR);
            }
            _ => self.drain_receiver(),
        }
        Ok(InterruptClaim::Handled)
    }
}

fn probe(device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let memory = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("dw-apb-uart: no memory resource")?;
    let size = memory.size()?;

    let property = |name, default| match device.property(name) {
        Some(property) => property.as_usize().ok_or("dw-apb-uart: malformed property"),
        None => Ok(default),
    };
    let shift = property("reg-shift", 0)?;
    let wide = match property("reg-io-width", 1)? {
        1 => false,
        4 if shift >= 2 => true,
        _ => return Err("dw-apb-uart: unsupported reg-io-width"),
    };
    if shift > 3 || size < (USR + 1) << shift {
        return Err("dw-apb-uart: registers do not fit the memory resource");
    }

    let registers = Registers {
        base: scarlet::vm::ioremap(memory.start, size)?,
        shift,
        wide,
    };
    let uart = Arc::new(DwApbUart::new(registers));
    uart.init();

    if EMERGENCY_REGISTERS.load(Ordering::Acquire).is_null() {
        EMERGENCY_REGISTERS.store(Box::into_raw(Box::new(registers)), Ordering::Release);
        scarlet::log::register_emergency_putc(emergency_putc);
    }

    let interrupt = device
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::IRQ);
    match interrupt {
        Some(resource) => {
            let interrupt_id = scarlet::interrupt::register_and_enable_platform_irq_device(
                resource,
                uart.clone(),
                scarlet::arch::get_cpu().get_cpuid() as u32,
            )
            .map_err(|_| "dw-apb-uart: failed to register the interrupt")?;
            uart.enable_receive_interrupt(interrupt_id);
            scarlet::println!(
                "[dw-apb-uart] {}: paddr={:#x} irq={}",
                device.name(),
                memory.start,
                interrupt_id
            );
        }
        None => scarlet::println!(
            "[dw-apb-uart] {}: paddr={:#x}, no interrupt: output only",
            device.name(),
            memory.start
        ),
    }

    DeviceManager::get_manager().register_device(uart);
    Ok(())
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Ok(())
}

fn register_driver() {
    let driver = Box::new(PlatformDeviceDriver::new(
        "dw-apb-uart",
        probe,
        remove,
        vec!["snps,dw-apb-uart"],
    ));
    DeviceManager::get_manager().register_driver(driver, DriverPriority::Core);
}

scarlet::driver_initcall!(register_driver);

#[used]
static SCARLET_DRIVER_DW_APB_UART_ANCHOR: fn() = force_link;

/// Keeps the driver's initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
