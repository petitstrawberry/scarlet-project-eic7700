#![no_std]
// Debug build: log every send attempt.
// (removed after bring-up)

//! Synopsys DesignWare MAC (the version 5.50a register set) for the EIC7700's
//! first Ethernet port, with the RTL8211F PHY on its MDIO bus.
//!
//! Descriptors and packet buffers live in pages allocated from the kernel
//! allocator and flushed through the CCache before the MAC reads them.

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::any::Any;
use core::sync::atomic::{AtomicBool, Ordering};

use scarlet::{
    arch::mmio,
    device::{
        Device, DeviceType,
        events::InterruptCapableDevice,
        manager::{DeviceManager, DriverPriority},
        network::{
            DevicePacket, EthernetDevice, MacAddress, NetworkDevice, NetworkInterfaceConfig,
            NetworkStats,
        },
        platform::{
            PlatformDeviceDriver, PlatformDeviceInfo, PlatformProbeOptions,
            resource::PlatformDeviceResourceType,
        },
    },
    interrupt::{InterruptClaim, InterruptId, InterruptResult},
    network::ethernet_interface::EthernetNetworkInterface,
    object::capability::{ControlOps, MemoryMappingOps, Selectable},
    println,
    sync::IrqSpinLock,
    vm,
};

const RX_COUNT: usize = 64;
const TX_COUNT: usize = 64;
const BUFFER_SIZE: usize = 2048;
const DESC_SIZE: usize = 16;
/// Descriptors per cache line. The cache maintenance on this SoC writes a
/// whole 64-byte line back, so the CPU only ever writes RX descriptors one
/// full line at a time, once the DMA has finished with all four.
const DESCS_PER_LINE: usize = 64 / DESC_SIZE;
/// How long a send waits for the DMA to finish the other descriptors in a
/// cache line: a few full frames at 10 Mbit/s.
const TX_LINE_WAIT_US: u64 = 5_000;

mod mac {
    pub const CONFIG: usize = 0x0000;
    pub const PACKET_FILTER: usize = 0x0008;
    pub const RXQ_CTRL0: usize = 0x00a0;
    pub const MDIO_ADDR: usize = 0x0200;
    pub const MDIO_DATA: usize = 0x0204;
    pub const ADDR_HIGH: usize = 0x0300;
    pub const ADDR_LOW: usize = 0x0304;
    pub const HW_FEATURE0: usize = 0x011c;
    pub const HW_FEATURE1: usize = 0x0120;
    pub const HW_FEATURE2: usize = 0x0124;
    pub const DMA_BUS_MODE: usize = 0x1000;
    pub const DMA_SYS_BUS_MODE: usize = 0x1004;
    pub const DMA_STATUS: usize = 0x1008;
    pub const DMA_AXI_BUS_MODE: usize = 0x1028;
    // Channel 0 (DMA_CHAN_BASE_ADDR 0x1100, offset 0x80).
    pub const CHAN_CONTROL: usize = 0x1100;
    pub const CHAN_TX_CONTROL: usize = 0x1104;
    pub const CHAN_RX_CONTROL: usize = 0x1108;
    pub const CHAN_TX_BASE_HI: usize = 0x1110;
    pub const CHAN_TX_BASE: usize = 0x1114;
    pub const CHAN_RX_BASE_HI: usize = 0x1118;
    pub const CHAN_RX_BASE: usize = 0x111c;
    pub const CHAN_TX_END: usize = 0x1120;
    pub const CHAN_RX_END: usize = 0x1128;
    pub const CHAN_TX_RING_LEN: usize = 0x112c;
    pub const CHAN_RX_RING_LEN: usize = 0x1130;
    pub const CHAN_INTR_ENA: usize = 0x1134;
    pub const CHAN_RX_WATCHDOG: usize = 0x1138;
    pub const CHAN_STATUS: usize = 0x1160;
    // MTL channel 0 (MTL_CHAN_BASE_ADDR 0xd00, offset 0x40).
    pub const MTL_TX_OP_MODE: usize = 0x0d00;
    pub const MTL_RX_OP_MODE: usize = 0x0d30;
}

mod config {
    pub const FES: u32 = 1 << 14;
    pub const PS: u32 = 1 << 15;
    pub const DM: u32 = 1 << 13;
    pub const TE: u32 = 1 << 1;
    pub const RE: u32 = 1 << 0;
    pub const SPEED_MASK: u32 = (1 << 14) | (1 << 15);
}

mod packet_filter {
    pub const PR: u32 = 1 << 0;
    pub const HMC: u32 = 1 << 2;
    pub const PM: u32 = 1 << 4;
    pub const HPF: u32 = 1 << 10;
}

mod dma_bus_mode {
    pub const SFT_RESET: u32 = 1 << 0;
    pub const EAME: u32 = 1 << 11;
}

mod dma_sys_bus {
    pub const FB: u32 = 1 << 0;
    pub const MB: u32 = 1 << 14;
    pub const PBL_SHIFT: u32 = 16;
    pub const BLEN_DEFAULT: u32 = 0xfe;
}

mod chan_status {
    pub const TI: u32 = 1 << 0; // see chan_status
    pub const RI: u32 = 1 << 6;
    pub const NIS: u32 = 1 << 15;
    pub const AIS: u32 = 1 << 14;
}

mod chan_intr {
    pub const TIE: u32 = 1 << 0;
    pub const RIE: u32 = 1 << 6;
    pub const NIE: u32 = 1 << 15;
    pub const AIE: u32 = 1 << 14;
    pub const FBE: u32 = 1 << 12;
}

mod mtl {
    pub const TX_EN: u32 = 1 << 3;
    pub const TX_TSF: u32 = 1 << 1;
    pub const RX_RSF: u32 = 1 << 5;
}

// DWmac4 normal descriptors (databook 4.xx / 5.20+):
// des0 = buffer1 address, des1 = buffer2 address (low) / control (high),
// des2 = buffer sizes + IOC (TX write) or buffer1 valid etc.,
const OWN: u32 = 1 << 31;
const RX_BUF1_VALID: u32 = 1 << 24;
const RX_INT_ON_COMPLETION: u32 = 1 << 30;
const RX_LAST_DESCRIPTOR: u32 = 1 << 28;
const RX_FIRST_DESCRIPTOR: u32 = 1 << 29;
const RX_PACKET_SIZE_MASK: u32 = 0x7fff;
const RX_ERROR_SUMMARY: u32 = 1 << 15;
const TX_BUF1_SIZE_MASK: u32 = 0x3fff;
const TX_INTERRUPT_ON_COMPLETION: u32 = 1 << 31;
const TX_FIRST_DESCRIPTOR: u32 = 1 << 29;
const TX_LAST_DESCRIPTOR: u32 = 1 << 28;

#[derive(Clone, Copy)]
struct Registers {
    base: usize,
}

impl Registers {
    fn read(self, register: usize) -> u32 {
        // SAFETY: `base` is a permanent mapping, which `probe` checked to
        // hold every register this driver names.
        unsafe { mmio::read32(self.base + register) }
    }
    fn write(self, register: usize, value: u32) {
        // SAFETY: As in `read`.
        unsafe { mmio::write32(self.base + register, value) }
    }
    fn modify(self, register: usize, clear: u32, set: u32) {
        self.write(register, (self.read(register) & !clear) | set);
    }
}

struct Ring {
    /// Descriptors: virtual and physical address.
    base: usize,
    phys: u64,
    /// Buffers, `BUFFER_SIZE` each: virtual and physical address.
    buffers: usize,
    buffers_phys: u64,
}

struct Dwmac {
    registers: Registers,
    _pool: scarlet::mem::page::ContiguousPages,
    _clocks: Vec<scarlet::device::clk::ClkHandle>,
    mac: MacAddress,
    tx_ring: Ring,
    rx_ring: Ring,
    interrupt_id: IrqSpinLock<Option<InterruptId>>,
    stats: IrqSpinLock<NetworkStats>,
    link_up: AtomicBool,
    tx_head: IrqSpinLock<usize>,
    tx_tail: IrqSpinLock<usize>,
    rx_head: IrqSpinLock<usize>,
}

impl Dwmac {
    fn desc(&self, ring: &Ring, index: usize) -> (u32, u32, u32, u32) {
        let at = ring.base + index * DESC_SIZE;
        // SAFETY: Descriptors live in the pool alias, which this driver maps
        // and owns for its lifetime.
        unsafe {
            (
                core::ptr::read_volatile(at as *const u32),
                core::ptr::read_volatile((at + 4) as *const u32),
                core::ptr::read_volatile((at + 8) as *const u32),
                core::ptr::read_volatile((at + 12) as *const u32),
            )
        }
    }
    fn set_desc(&self, ring: &Ring, index: usize, a: u32, b: u32, c: u32, d: u32) {
        let at = ring.base + index * DESC_SIZE;
        // SAFETY: As in `desc`.
        unsafe {
            core::ptr::write_volatile(at as *mut u32, a);
            core::ptr::write_volatile((at + 4) as *mut u32, b);
            core::ptr::write_volatile((at + 8) as *mut u32, c);
            core::ptr::write_volatile((at + 12) as *mut u32, d);
        }
    }
}

impl Dwmac {
    fn reclaim_tx(&self) {
        loop {
            let tail = *self.tx_tail.lock();
            let head = *self.tx_head.lock();
            if tail == head {
                return;
            }
            scarlet::arch::clean_invalidate_dcache_to_poc_range(
                self.tx_ring.base + tail * DESC_SIZE,
                DESC_SIZE,
            );
            let (des0, _, _, des3) = self.desc(&self.tx_ring, tail);
            let _ = des0;
            if des3 & OWN != 0 {
                return;
            }
            if des3 & (1 << 15) != 0 {
                let mut stats = self.stats.lock();
                stats.tx_errors += 1;
            }
            *self.tx_tail.lock() = (tail + 1) % TX_COUNT;
        }
    }
    /// Whether the DMA still owns a descriptor other than `index` in the
    /// cache line that holds `index`.
    fn line_busy(&self, index: usize) -> bool {
        let tail = *self.tx_tail.lock();
        let pending = (index + TX_COUNT - tail) % TX_COUNT;
        let first = index - index % DESCS_PER_LINE;
        (first..first + DESCS_PER_LINE)
            .filter(|&other| other != index)
            .any(|other| (other + TX_COUNT - tail) % TX_COUNT < pending)
    }
    /// Hands one cache line of RX descriptors, `first..first + DESCS_PER_LINE`,
    /// back to the DMA and moves the tail to the last of them.
    fn repost_rx_line(&self, first: usize) {
        for index in first..first + DESCS_PER_LINE {
            let buf_phys = self.rx_ring.buffers_phys + (index * BUFFER_SIZE) as u64;
            self.set_desc(
                &self.rx_ring,
                index,
                buf_phys as u32,
                0,
                0,
                OWN | RX_BUF1_VALID | RX_INT_ON_COMPLETION,
            );
        }
        scarlet::arch::clean_dcache_to_poc_range(
            self.rx_ring.base + first * DESC_SIZE,
            DESCS_PER_LINE * DESC_SIZE,
        );
        // The tail names the last descriptor handed back (as U-Boot's eqos
        // driver does): one past it would equal the DMA's current
        // descriptor once the ring wraps, which stops reception.
        let last = first + DESCS_PER_LINE - 1;
        self.registers.write(
            mac::CHAN_RX_END,
            (self.rx_ring.phys + (last * DESC_SIZE) as u64) as u32,
        );
    }
}

impl Device for Dwmac {
    fn device_type(&self) -> DeviceType {
        DeviceType::Network
    }
    fn name(&self) -> &'static str {
        "eic7700-dwmac"
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn as_network_device(&self) -> Option<&dyn NetworkDevice> {
        Some(self)
    }
}

impl ControlOps for Dwmac {
    fn control(&self, _command: u32, _arg: usize) -> Result<i32, &'static str> {
        Err("Control operations not supported")
    }
}

impl MemoryMappingOps for Dwmac {
    fn get_mapping_info(
        &self,
        _offset: usize,
        _length: usize,
    ) -> Result<scarlet::object::capability::MemoryMappingInfo, &'static str> {
        Err("Memory mapping not supported for network device")
    }
    fn on_mapped(&self, _vaddr: usize, _paddr: u64, _length: usize, _offset: usize) {}
    fn on_unmapped(&self, _vaddr: usize, _length: usize) {}
    fn supports_mmap(&self) -> bool {
        false
    }
}

impl Selectable for Dwmac {
    fn wait_until_ready(
        &self,
        _interest: scarlet::object::capability::selectable::ReadyInterest,
        _trapframe: &mut scarlet::arch::Trapframe,
        _timeout_ticks: Option<u64>,
        _min_wait_ticks: u64,
    ) -> scarlet::object::capability::selectable::SelectWaitOutcome {
        scarlet::object::capability::selectable::SelectWaitOutcome::Ready
    }
}

impl NetworkDevice for Dwmac {
    fn get_interface_name(&self) -> &'static str {
        "eth0"
    }
    fn get_mac_address(&self) -> Result<MacAddress, &'static str> {
        Ok(self.mac)
    }
    fn get_mtu(&self) -> Result<usize, &'static str> {
        Ok(1500)
    }
    fn get_interface_config(&self) -> Result<NetworkInterfaceConfig, &'static str> {
        Ok(NetworkInterfaceConfig::new(self.mac, 1500, "eth0").with_multicast())
    }
    fn send_packet(&self, packet: DevicePacket) -> Result<(), &'static str> {
        if packet.len > BUFFER_SIZE {
            println!(
                "[eic7700-dwmac] send: frame too large {} > {}",
                packet.len, BUFFER_SIZE
            );
            return Err("frame too large");
        }
        // Reclaim completed descriptors first.
        self.reclaim_tx();
        let head = *self.tx_head.lock();
        let tail = *self.tx_tail.lock();
        if (head + 1) % TX_COUNT == tail {
            println!(
                "[eic7700-dwmac] send: ring full head={} tail={}",
                head, tail
            );
            return Err("transmit ring full");
        }
        // The DMA is not coherent with the CPU's caches, and writing a
        // descriptor writes back its whole cache line. A completion the DMA
        // wrote to another descriptor in that line would be lost, and that
        // descriptor would look busy for good. Wait for the line's other
        // descriptors to complete before writing into it.
        let deadline = scarlet::time::current_time() + TX_LINE_WAIT_US;
        while self.line_busy(head) {
            if scarlet::time::current_time() > deadline {
                return Err("transmit descriptor line busy");
            }
            core::hint::spin_loop();
            self.reclaim_tx();
        }
        let index = head;
        let at = self.tx_ring.buffers + index * BUFFER_SIZE;
        // SAFETY: The buffer is in the allocated pool and owned by this driver.
        unsafe {
            core::ptr::copy_nonoverlapping(packet.as_slice().as_ptr(), at as *mut u8, packet.len)
        };
        scarlet::arch::clean_dcache_to_poc_range(at, packet.len);
        // DWmac4 normal TX descriptor (write format):
        // des0 = buffer1 address, des1 = buffer2 address (0),
        // des2 = buffer1 size [13:0] | IOC [31],
        // des3 = packet size [14:0] | CIC [17:16] | FD [29] | LD [28] | OWN [31].
        let des2 = ((packet.len as u32) & TX_BUF1_SIZE_MASK) | TX_INTERRUPT_ON_COMPLETION;
        let mut des3 = (packet.len as u32) & 0x7fff;
        // CIC=0: no offload (frame contents are already final).
        des3 |= TX_FIRST_DESCRIPTOR | TX_LAST_DESCRIPTOR;
        // Write address/sizes first, OWN last.
        self.set_desc(
            &self.tx_ring,
            index,
            (self.tx_ring.buffers_phys + (index * BUFFER_SIZE) as u64) as u32,
            0,
            des2,
            des3,
        );
        scarlet::arch::clean_dcache_to_poc_range(self.tx_ring.base + index * DESC_SIZE, DESC_SIZE);
        // Hand to hardware.
        self.set_desc(
            &self.tx_ring,
            index,
            (self.tx_ring.buffers_phys + (index * BUFFER_SIZE) as u64) as u32,
            0,
            des2,
            des3 | OWN,
        );
        scarlet::arch::clean_dcache_to_poc_range(self.tx_ring.base + index * DESC_SIZE, DESC_SIZE);
        *self.tx_head.lock() = (index + 1) % TX_COUNT;
        {
            let mut stats = self.stats.lock();
            stats.tx_packets += 1;
            stats.tx_bytes += packet.len as u64;
        }
        self.registers.write(
            mac::CHAN_TX_END,
            (self.tx_ring.phys + ((index + 1) * DESC_SIZE) as u64) as u32,
        );
        Ok(())
    }
    fn receive_packets(&self) -> Result<Vec<DevicePacket>, &'static str> {
        let mut packets = Vec::new();
        let mut index = *self.rx_head.lock();
        for _ in 0..RX_COUNT {
            // Only invalidates: this driver never leaves an RX line dirty.
            scarlet::arch::clean_invalidate_dcache_to_poc_range(
                self.rx_ring.base + index * DESC_SIZE,
                DESC_SIZE,
            );
            let (_, _, _, des3) = self.desc(&self.rx_ring, index);
            if des3 & OWN != 0 {
                break;
            }
            let length = (des3 & RX_PACKET_SIZE_MASK) as usize;
            let whole = des3 & (RX_FIRST_DESCRIPTOR | RX_LAST_DESCRIPTOR)
                == RX_FIRST_DESCRIPTOR | RX_LAST_DESCRIPTOR;
            if des3 & RX_ERROR_SUMMARY != 0 || !whole || length == 0 || length > BUFFER_SIZE {
                self.stats.lock().rx_errors += 1;
            } else {
                let at = self.rx_ring.buffers + index * BUFFER_SIZE;
                scarlet::arch::clean_invalidate_dcache_to_poc_range(at, length);
                // SAFETY: The DMA has finished writing this buffer, and the
                // pool stays mapped for the driver's lifetime.
                let frame = unsafe { core::slice::from_raw_parts(at as *const u8, length) };
                let mut packet = DevicePacket::new();
                packet.set_data(frame);
                {
                    let mut stats = self.stats.lock();
                    stats.rx_packets += 1;
                    stats.rx_bytes += length as u64;
                }
                packets.push(packet);
            }
            if index % DESCS_PER_LINE == DESCS_PER_LINE - 1 {
                self.repost_rx_line(index + 1 - DESCS_PER_LINE);
            }
            index = (index + 1) % RX_COUNT;
        }
        *self.rx_head.lock() = index;
        Ok(packets)
    }
    fn set_promiscuous_mode(&self, enabled: bool) -> Result<(), &'static str> {
        let mut filter = packet_filter::HPF;
        if enabled {
            filter |= packet_filter::PR;
        }
        self.registers.write(mac::PACKET_FILTER, filter);
        Ok(())
    }
    fn init_network(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
    fn is_link_up(&self) -> bool {
        self.link_up.load(Ordering::Relaxed)
    }
    fn get_stats(&self) -> NetworkStats {
        self.stats.lock().clone()
    }
}

impl EthernetDevice for Dwmac {
    fn mac_address(&self) -> Result<MacAddress, &'static str> {
        Ok(self.mac)
    }
}

impl InterruptCapableDevice for Dwmac {
    fn handle_interrupt(&self) -> InterruptResult<()> {
        self.claim_interrupt().map(|_| ())
    }
    fn interrupt_id(&self) -> Option<InterruptId> {
        *self.interrupt_id.lock()
    }
    fn claim_interrupt(&self) -> InterruptResult<InterruptClaim> {
        let status = self.registers.read(mac::CHAN_STATUS);
        if status & (chan_status::NIS | chan_status::AIS) == 0 {
            return Ok(InterruptClaim::NotMine);
        }
        self.registers.write(mac::CHAN_STATUS, status);
        if status & chan_status::TI != 0 {
            self.reclaim_tx();
        }
        if status & chan_status::RI != 0 {
            if let Ok(packets) = self.receive_packets() {
                if !packets.is_empty() {
                    scarlet::network::receive::enqueue_rx_packets(
                        alloc::sync::Arc::from("eth0"),
                        packets,
                    );
                }
            }
        }
        Ok(InterruptClaim::Handled)
    }
}

fn mdio_csr(rate_code: u32) -> u32 {
    rate_code << 8
}

fn mdio_read(registers: Registers, phy: u32, reg: u32) -> Option<u16> {
    // Wait for any previous operation.
    let deadline = scarlet::time::current_time() + 100_000;
    while scarlet::time::current_time() < deadline && registers.read(mac::MDIO_ADDR) & 1 != 0 {
        core::hint::spin_loop();
    }
    let address = (1u32) | ((phy & 0x1f) << 21) | ((reg & 0x1f) << 16) | (3 << 2) | mdio_csr(4);
    registers.write(mac::MDIO_ADDR, address);
    let deadline = scarlet::time::current_time() + 100_000;
    while scarlet::time::current_time() < deadline {
        if registers.read(mac::MDIO_ADDR) & 1 == 0 {
            return Some(registers.read(mac::MDIO_DATA) as u16);
        }
        core::hint::spin_loop();
    }
    None
}

fn mdio_write(registers: Registers, phy: u32, reg: u32, value: u16) {
    let deadline = scarlet::time::current_time() + 100_000;
    while scarlet::time::current_time() < deadline && registers.read(mac::MDIO_ADDR) & 1 != 0 {
        core::hint::spin_loop();
    }
    registers.write(mac::MDIO_DATA, value as u32 & 0xffff);
    let address = (1u32) | ((phy & 0x1f) << 21) | ((reg & 0x1f) << 16) | (1 << 2) | mdio_csr(4);
    registers.write(mac::MDIO_ADDR, address);
    let deadline = scarlet::time::current_time() + 100_000;
    while scarlet::time::current_time() < deadline && registers.read(mac::MDIO_ADDR) & 1 != 0 {
        core::hint::spin_loop();
    }
}

fn probe(info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let manager = DeviceManager::get_manager();
    let mut clocks = Vec::new();
    for index in 0..3 {
        let clock = manager.resolve_clk_by_index(info, index)?;
        clock
            .prepare_enable()
            .map_err(|_| "eic7700-dwmac: failed to enable a clock")?;
        clocks.push(clock);
    }
    let memory = info
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::MEM)
        .ok_or("eic7700-dwmac: no memory resource")?;
    let size = memory.size()?;
    if size < 0x1200 {
        return Err("eic7700-dwmac: registers do not fit the memory resource");
    }
    let base = vm::ioremap(memory.start, size)?;
    let registers = Registers { base };

    // Read hardware features before reset erases them.
    let feat1 = registers.read(mac::HW_FEATURE1);
    let tx_fifo = 128usize << ((feat1 >> 6) & 0x1f);
    let rx_fifo = 128usize << (feat1 & 0x1f);

    // DMA software reset (bus mode register 0x1000 bit0).
    registers.modify(mac::DMA_BUS_MODE, 0, dma_bus_mode::SFT_RESET);
    let deadline = scarlet::time::current_time() + 1_000_000;
    while scarlet::time::current_time() < deadline
        && registers.read(mac::DMA_BUS_MODE) & dma_bus_mode::SFT_RESET != 0
    {
        core::hint::spin_loop();
    }

    // EIC7700 HSP glue (from dwmac-eic7700.c): RGMII select, TX clock select,
    // AXI low-power wake, and AAL in system bus mode.
    {
        let hsp = vm::ioremap(0x50440000u64, 0x2000)?;
        // SAFETY: HSP block mapped above, offsets < size.
        unsafe {
            // pinctrl RGMII select at 0x51600080+0x290: value 3
            let pinctrl = vm::ioremap(0x51600080u64, 0x1000)?;
            core::ptr::write_volatile((pinctrl + 0x290) as *mut u32, 3u32);
            // ETH0 phy ctrl 0x100: ETH_TX_CLK_SEL(16) | ETH_PHY_INTF_SELI(0)
            let v = core::ptr::read_volatile((hsp + 0x100) as *const u32);
            core::ptr::write_volatile((hsp + 0x100) as *mut u32, v | (1 << 16) | 1);
            // ETH0 AXI LP ctrl 0x108: CSYSREQ
            let v2 = core::ptr::read_volatile((hsp + 0x108) as *const u32);
            core::ptr::write_volatile((hsp + 0x108) as *mut u32, v2 | 1);
        }
        // System bus mode: AAL (bit12) as vendor sets dma_cfg->aal.
        registers.modify(
            mac::DMA_SYS_BUS_MODE,
            0,
            0x1c | (1 << 16) | (1 << 24) | (1 << 12) | (1 << 11),
        );
    }

    // AXI bus mode: enable all burst lengths.
    let axi = registers.read(mac::DMA_AXI_BUS_MODE);
    registers.write(
        mac::DMA_AXI_BUS_MODE,
        (axi & !(0xfeu32)) | dma_sys_bus::BLEN_DEFAULT | (1 << 13),
    );
    // TX clock (SYS_CRG ETH0_CTRL 0x158): 1000M = 125 MHz (0x80000021).
    // U-Boot leaves 0x80000641 (10M) after an SD boot; Linux sets per-speed in fix_mac_speed.
    {
        let crg = vm::ioremap(0x51828000u64, 0x300)?;
        // SAFETY: CRG block mapped above.
        // SAFETY: CRG block mapped above.
        unsafe { core::ptr::write_volatile((crg + 0x158) as *mut u32, 0x80000021u32) };
        let hsp = vm::ioremap(0x50440000u64, 0x2000)?;
        // RGMII pad delays for 1000M, as the vendor U-Boot programs them for
        // eth0 (phy-mode rgmii-txid, dly-param-1000m).
        // SAFETY: HSP block mapped above.
        unsafe {
            core::ptr::write_volatile((hsp + 0x114) as *mut u32, 0x2020_2020u32); // TXDATA
            core::ptr::write_volatile((hsp + 0x118) as *mut u32, 0x9620_5a20u32); // TXEN/RXDV
            core::ptr::write_volatile((hsp + 0x11c) as *mut u32, 0x2020_2020u32); // RXDATA
        }
    }
    // System bus mode stays at reset defaults.

    // MAC address from firmware registers, else a local default.
    // GMAC_ADDR_HIGH holds the top two bytes in bits 15:0 (AE is bit31);
    // GMAC_ADDR_LOW holds the low four bytes.
    let low = registers.read(mac::ADDR_LOW);
    let high = registers.read(mac::ADDR_HIGH);
    let mut mac_bytes = [0u8; 6];
    mac_bytes[0] = (low & 0xff) as u8;
    mac_bytes[1] = ((low >> 8) & 0xff) as u8;
    mac_bytes[2] = ((low >> 16) & 0xff) as u8;
    mac_bytes[3] = ((low >> 24) & 0xff) as u8;
    mac_bytes[4] = (high & 0xff) as u8;
    mac_bytes[5] = ((high >> 8) & 0xff) as u8;
    // Unusable firmware value (all zero, broadcast, multicast, or the
    // 0xff-filled slot U-Boot leaves): use a locally administered default.
    if mac_bytes == [0; 6]
        || mac_bytes == [0xff; 6]
        || mac_bytes[0] & 1 != 0
        || mac_bytes.iter().all(|b| *b == 0xff)
    {
        mac_bytes = [0x02, 0x45, 0x49, 0x43, 0x77, 0x00];
    }
    let mac_address = MacAddress::new(mac_bytes);
    // Linux: HIGH = AE | addr[5]<<8 | addr[4];
    // LOW = addr[3]<<24 | addr[2]<<16 | addr[1]<<8 | addr[0].
    // HIGH goes first: the write to LOW is what latches the address.
    registers.write(
        mac::ADDR_HIGH,
        (1u32 << 31) | (((mac_bytes[5] as u32) << 8) | mac_bytes[4] as u32),
    );
    registers.write(
        mac::ADDR_LOW,
        ((mac_bytes[3] as u32) << 24)
            | ((mac_bytes[2] as u32) << 16)
            | ((mac_bytes[1] as u32) << 8)
            | mac_bytes[0] as u32,
    );
    println!(
        "[eic7700-dwmac] mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac_bytes[0], mac_bytes[1], mac_bytes[2], mac_bytes[3], mac_bytes[4], mac_bytes[5]
    );

    // Allocate descriptor + buffer pool from the kernel allocator.
    let pool_pages_count =
        ((RX_COUNT + TX_COUNT) * DESC_SIZE + (RX_COUNT + TX_COUNT) * BUFFER_SIZE).div_ceil(4096);
    let pool = scarlet::mem::page::ContiguousPages::new_below(pool_pages_count, 0xffff_ffff)
        .ok_or("eic7700-dwmac: pool allocation failed")?;
    let pool_phys = pool.as_paddr();
    let pool_virt = pool.as_ptr() as usize;

    let desc_bytes = ((RX_COUNT + TX_COUNT) * DESC_SIZE) as u64;
    let rx_desc_virt = pool_virt;
    let tx_desc_virt = pool_virt + RX_COUNT * DESC_SIZE;
    let rx_buffers_virt = pool_virt + (RX_COUNT + TX_COUNT) * DESC_SIZE;
    let tx_buffers_virt = rx_buffers_virt + RX_COUNT * BUFFER_SIZE;

    for index in 0..RX_COUNT {
        // SAFETY: Descriptors are in the freshly allocated pool.
        unsafe {
            core::ptr::write_bytes((rx_desc_virt + index * DESC_SIZE) as *mut u8, 0, DESC_SIZE);
            core::ptr::write_volatile(
                (rx_desc_virt + index * DESC_SIZE) as *mut u32,
                (pool_phys + desc_bytes + (index * BUFFER_SIZE) as u64) as u32,
            );
            core::ptr::write_volatile(
                (rx_desc_virt + index * DESC_SIZE + 12) as *mut u32,
                OWN | RX_BUF1_VALID | RX_INT_ON_COMPLETION,
            );
        }
    }
    for index in 0..TX_COUNT {
        // SAFETY: As above.
        unsafe {
            core::ptr::write_bytes((tx_desc_virt + index * DESC_SIZE) as *mut u8, 0, DESC_SIZE);
            core::ptr::write_volatile(
                (tx_desc_virt + index * DESC_SIZE) as *mut u32,
                (pool_phys + desc_bytes + (RX_COUNT * BUFFER_SIZE + index * BUFFER_SIZE) as u64)
                    as u32,
            );
        }
    }
    scarlet::arch::clean_dcache_to_poc_range(pool_virt, pool_pages_count * 4096);

    // Channel 0 base addresses and ring lengths.
    registers.write(
        mac::CHAN_TX_BASE,
        (pool_phys + (RX_COUNT * DESC_SIZE) as u64) as u32,
    );
    registers.write(mac::CHAN_RX_BASE, pool_phys as u32);
    registers.write(
        mac::CHAN_TX_BASE_HI,
        ((pool_phys + (RX_COUNT * DESC_SIZE) as u64) >> 32) as u32,
    );
    registers.write(mac::CHAN_RX_BASE_HI, (pool_phys >> 32) as u32);
    registers.write(mac::CHAN_TX_RING_LEN, (TX_COUNT - 1) as u32);
    registers.write(mac::CHAN_RX_RING_LEN, (RX_COUNT - 1) as u32);
    // PBL fields (Linux dwmac4_dma_init_*_chan): TXPBL/RXPBL=8, OSP, PBLx8.
    registers.modify(mac::CHAN_CONTROL, 0, 1 << 16);
    registers.modify(mac::CHAN_TX_CONTROL, 0, (8 << 16) | (1 << 12) | (1 << 4));
    registers.modify(mac::CHAN_RX_CONTROL, 0, 8 << 16);
    // RX buffer size in bytes (RBSZ bits 14:1), as Linux dwmac4_set_bfsize.
    registers.modify(
        mac::CHAN_RX_CONTROL,
        0x3ffe,
        ((BUFFER_SIZE as u32) << 1) & 0x3ffe,
    );
    // TX/RX channel interrupt enables (NIE | AIE | FBE | RIE | TIE).
    // Mask MMC counter interrupts.
    registers.write(0x70c, 0xffff_ffff);
    registers.write(0x710, 0xffff_ffff);
    registers.write(0x800, 0xffff_ffff);
    registers.write(
        mac::CHAN_INTR_ENA,
        chan_intr::NIE | chan_intr::AIE | chan_intr::FBE | chan_intr::RIE | chan_intr::TIE,
    );
    // Clear stale MTL overflow bits (Q0 status 0xd2c write-1-to-clear bit16/0).
    registers.write(0xd2c, (1 << 16) | 1);
    // MTL: store-and-forward, enable TX queue 0, size queues to the FIFOs.
    {
        let tqs = ((tx_fifo / 256 - 1) as u32) << 16;
        registers.modify(
            mac::MTL_TX_OP_MODE,
            0x1ff_0000,
            tqs | mtl::TX_TSF | mtl::TX_EN,
        );
        let rqs = ((rx_fifo / 256 - 1) as u32) << 20;
        registers.modify(mac::MTL_RX_OP_MODE, 0x3ff0_0000, rqs | mtl::RX_RSF);
    }
    // Enable RX queue 0 in DCB mode (bit 1) before starting DMA.
    registers.modify(mac::RXQ_CTRL0, 0b11, 0b10);
    // Start DMA channels.
    registers.modify(mac::CHAN_TX_CONTROL, 0, 1 << 0);
    registers.modify(mac::CHAN_RX_CONTROL, 0, 1 << 0);
    // Tail pointers are byte addresses of the descriptor just past the ring
    // (RX) or the first descriptor (TX), as in Linux stmmac.
    registers.write(
        mac::CHAN_RX_END,
        (pool_phys + (RX_COUNT * DESC_SIZE) as u64) as u32,
    );
    registers.write(
        mac::CHAN_TX_END,
        (pool_phys + (RX_COUNT * DESC_SIZE) as u64) as u32,
    );
    // MAC: 1000 Mbps full duplex (FES=0 PS=0 DM=1), TE+RE on.
    // ACS(20)|CST(21): strip/check FCS so descriptor length matches payload.
    registers.modify(
        mac::CONFIG,
        config::SPEED_MASK | config::DM,
        config::DM | config::TE | config::RE | (1 << 20) | (1 << 21),
    );
    registers.write(mac::PACKET_FILTER, packet_filter::HPF);

    let mut link_up = false;
    let mut phy_addr_found = 0xffu32;
    for phy in 0..32 {
        let Some(id1) = mdio_read(registers, phy, 2) else {
            continue;
        };
        let Some(id2) = mdio_read(registers, phy, 3) else {
            continue;
        };
        println!("[eic7700-dwmac] PHY {} id {:04x}:{:04x}", phy, id1, id2);
        if id1 == 0x001c && (id2 & 0xfff0) == 0xc910 {
            phy_addr_found = phy;
            // RTL8211F delays for rgmii-txid: page 0xd08, TX delay (reg 0x11
            // bit 8) on, RX delay (reg 0x15 bit 3) off.
            {
                let saved = mdio_read(registers, phy, 31).unwrap_or(0);
                mdio_write(registers, phy, 31, 0xd08);
                if let Some(v) = mdio_read(registers, phy, 0x11) {
                    mdio_write(registers, phy, 0x11, v | (1 << 8));
                }
                if let Some(v) = mdio_read(registers, phy, 0x15) {
                    mdio_write(registers, phy, 0x15, v & !(1 << 3));
                }
                mdio_write(registers, phy, 31, saved);
            }
            // Advertise 1000BASE-T full, restart autonegotiation (reg4 ADVERTISE, reg9 1000CTRL).
            mdio_write(registers, phy, 4, 0x0de1);
            mdio_write(registers, phy, 9, 0x0200);
            mdio_write(registers, phy, 0, (1 << 12) | (1 << 9));
            for _ in 0..100 {
                scarlet::time::udelay(50_000);
                if let Some(status) = mdio_read(registers, phy, 1) {
                    if status & (1 << 2) != 0 {
                        link_up = true;
                        break;
                    }
                }
            }
            println!(
                "[eic7700-dwmac] PHY {} link {}",
                phy,
                if link_up {
                    "up"
                } else {
                    "down (autonegotiating)"
                },
            );
            break;
        }
    }
    let _ = phy_addr_found;

    let device = Arc::new(Dwmac {
        registers,
        _pool: pool,
        _clocks: clocks,
        mac: mac_address,
        tx_ring: Ring {
            base: tx_desc_virt,
            phys: pool_phys + (RX_COUNT * DESC_SIZE) as u64,
            buffers: tx_buffers_virt,
            buffers_phys: pool_phys + (tx_buffers_virt - pool_virt) as u64,
        },
        rx_ring: Ring {
            base: rx_desc_virt,
            phys: pool_phys,
            buffers: rx_buffers_virt,
            buffers_phys: pool_phys + (rx_buffers_virt - pool_virt) as u64,
        },
        interrupt_id: IrqSpinLock::new(None),
        stats: IrqSpinLock::new(NetworkStats::default()),
        link_up: AtomicBool::new(link_up),
        tx_head: IrqSpinLock::new(0),
        tx_tail: IrqSpinLock::new(0),
        rx_head: IrqSpinLock::new(0),
    });

    if let Some(resource) = info
        .get_resources()
        .iter()
        .find(|resource| resource.res_type == PlatformDeviceResourceType::IRQ)
    {
        let interrupt_id = scarlet::interrupt::register_and_enable_platform_irq_device(
            resource,
            device.clone(),
            scarlet::arch::get_cpu().get_cpuid() as u32,
        )
        .map_err(|_| "eic7700-dwmac: failed to register the interrupt")?;
        device.interrupt_id.lock().replace(interrupt_id);
    }

    DeviceManager::get_manager().register_device(device.clone());

    let interface = Arc::new(EthernetNetworkInterface::new("eth0", device.clone()));
    scarlet::network::get_network_manager().register_interface("eth0", interface.clone())?;
    if let Some(eth_layer) =
        scarlet::network::protocol_stack::get_network_manager().get_layer("ethernet")
    {
        if let Some(eth) = eth_layer
            .as_any()
            .downcast_ref::<scarlet::network::ethernet::EthernetLayer>()
        {
            eth.register_interface("eth0", mac_address, interface.clone());
            println!("[eic7700-dwmac] registered eth0 with EthernetLayer");
        }
    }
    println!("[eic7700-dwmac] registered eth0");
    Ok(())
}

fn remove(_device: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-dwmac: the network device is permanent")
}

fn register_driver() {
    let options = PlatformProbeOptions {
        deassert_resets: true,
        resolve_iommu: false,
        resolve_dma: false,
    };
    let driver = PlatformDeviceDriver::new(
        "eic7700-dwmac",
        probe,
        remove,
        vec!["eswin,eic7700-qos-eth", "snps,dwmac-5.50a"],
    )
    .with_probe_options(options);
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
}

scarlet::driver_initcall!(register_driver);

#[used]
static SCARLET_DRIVER_EIC7700_DWMAC_ANCHOR: fn() = force_link;

/// Keeps the driver's initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
