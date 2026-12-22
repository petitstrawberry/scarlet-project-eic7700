#![no_std]

//! The EIC7700's TRNG, reached through the security core.
//!
//! The application cores cannot read the TRNG themselves. The security core
//! (SCPU) serves it: a request frame goes into a shared buffer, the buffer's
//! address goes to the SCPU through mailbox 0, and the SCPU writes the reply
//! frame into the same buffer and answers through mailbox 1. The frame and
//! mailbox formats follow ESWIN's Linux drivers (eswin-ipc-scpu.c,
//! eswin-mailbox.c, eswin-rng.c).
//!
//! The CPU timing-jitter source is registered after this one, so it serves
//! whenever the SCPU does not answer. Any failure makes `read_entropy` return
//! zero bytes; a reply timeout turns the source off for good, since the SCPU
//! might still write the buffer later.

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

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
    random::{EntropySource, JitterEntropy, RandomManager},
    sync::Once,
    time,
};

// Mailbox registers (eswin-mailbox.c). Writes go to the U84-to-SCPU block,
// replies are read from the SCPU-to-U84 block.
const WR_DATA0: usize = 0x00;
const WR_DATA1: usize = 0x04;
const RD_DATA0: usize = 0x08;
const RD_DATA1: usize = 0x0c;
const FIFO_STATUS: usize = 0x10;
const MB_ERR: usize = 0x14;
const INT_CTRL: usize = 0x18;
const WR_LOCK: usize = 0x1c;
const FIFO_FULL: u32 = 1 << 0;
const FIFO_EMPTY: u32 = 1 << 1;
/// The U84's write lock bit (the node's `lock-bit`).
const LOCK_U84: u32 = 1 << 0;
/// Raises the SCPU's interrupt (the node's `irq-bit`).
const IRQ_SCPU: u32 = 1 << 1;
/// The U84's own interrupt bit, cleared before a send.
const IRQ_U84: u32 = 1 << 0;

// IPC frames (eswin-ipc-scpu.h).
const PREAMBLE_REQUEST: u32 = 0xbb45_65a6;
const PREAMBLE_RESPONSE: u32 = 0xcc45_78b5;
const SERVICE_TRNG: u32 = 10;
/// The reply's six words (preamble, number, service, IPC status, service
/// status and size), then the data and one XOR byte.
const RESPONSE_DATA: usize = 24;
const RESPONSE_FIXED: usize = 25;
/// Most bytes asked for in one request.
const MAX_REQUEST: usize = 256;
/// Bytes of the buffer the frames can use: the reply's fixed part and data.
const FRAME_BYTES: usize = RESPONSE_FIXED + MAX_REQUEST;

/// Wait for the mailbox lock and an empty FIFO.
const SEND_TIMEOUT_US: u64 = 10_000;
/// Wait for the SCPU's reply.
const REPLY_TIMEOUT_US: u64 = 1_000_000;
/// Bad replies in a row before the source is given up.
const MAX_FAILURES: u32 = 3;
/// Stale replies dropped before a send, at most.
const MAX_STALE: usize = 64;

struct Device {
    tx: usize,
    rx: usize,
    /// Kernel address of the shared buffer.
    buffer: usize,
    /// Its physical address, which the SCPU uses.
    buffer_pa: u32,
}

static DEVICE: Once<Device> = Once::new();
/// Set once probe's first request has succeeded.
static READY: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static DEAD: AtomicBool = AtomicBool::new(false);
static FAILURES: AtomicU32 = AtomicU32::new(0);
static NUMBER: AtomicU32 = AtomicU32::new(0);

fn read(base: usize, register: usize) -> u32 {
    // SAFETY: `base` is a permanent mapping of a mailbox block, which probe
    // checked to hold every register named here.
    unsafe { mmio::read32(base + register) }
}

fn write(base: usize, register: usize, value: u32) {
    // SAFETY: As in `read`.
    unsafe { mmio::write32(base + register, value) }
}

/// Orders memory and device accesses: the frame and its cache flush before
/// the doorbell, and the reply before reading the frame.
fn io_fence() {
    // SAFETY: A fence has no other effect.
    unsafe { core::arch::asm!("fence iorw, iorw", options(nostack)) };
}

fn xor(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0, |sum, byte| sum ^ byte)
}

#[derive(Debug)]
enum Error {
    Busy,
    Unavailable,
    StaleReplies,
    MailboxFull,
    SendTimeout,
    ReplyTimeout { d0: u32, d1: u32 },
    WrongAddress { d0: u32, d1: u32 },
    BadFrame,
}

impl Device {
    fn buffer(&self) -> &mut [u8] {
        // SAFETY: The buffer is one page this driver owns for the rest of
        // the kernel's life; only one request runs at a time (`BUSY`).
        unsafe { core::slice::from_raw_parts_mut(self.buffer as *mut u8, FRAME_BYTES) }
    }

    /// Send the 64-bit mailbox message (eswin-mailbox.c's send_data).
    fn send(&self, d0: u32, d1: u32) -> Result<(), Error> {
        if read(self.tx, FIFO_STATUS) & FIFO_FULL != 0 {
            return Err(Error::MailboxFull);
        }
        write(self.tx, INT_CTRL, read(self.tx, INT_CTRL) & !IRQ_U84);
        let deadline = time::current_time() + SEND_TIMEOUT_US;
        loop {
            write(self.tx, WR_LOCK, read(self.tx, WR_LOCK) & !0xfff);
            write(self.tx, WR_LOCK, read(self.tx, WR_LOCK) | LOCK_U84);
            let locked = read(self.tx, WR_LOCK) & LOCK_U84 != 0;
            if locked && read(self.tx, FIFO_STATUS) & FIFO_EMPTY != 0 {
                write(self.tx, WR_DATA0, d0);
                write(self.tx, WR_DATA1, d1 | 1 << 31);
                write(self.tx, INT_CTRL, read(self.tx, INT_CTRL) | IRQ_SCPU);
                return Ok(());
            }
            if time::current_time() >= deadline {
                return Err(Error::SendTimeout);
            }
            core::hint::spin_loop();
        }
    }

    /// Pop one reply message, if there is one.
    fn receive(&self) -> Option<(u32, u32)> {
        let d0 = read(self.rx, RD_DATA0);
        let d1 = read(self.rx, RD_DATA1);
        if d1 == 0 {
            return None;
        }
        write(self.rx, RD_DATA1, 0);
        Some((d0, d1))
    }

    /// One TRNG request. Returns the bytes copied into `out`.
    fn request(&self, out: &mut [u8]) -> Result<usize, Error> {
        let wanted = out.len().min(MAX_REQUEST);
        let number = NUMBER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        let frame = self.buffer();
        frame.fill(0);
        frame[0..4].copy_from_slice(&PREAMBLE_REQUEST.to_le_bytes());
        frame[4..8].copy_from_slice(&number.to_le_bytes());
        frame[8..12].copy_from_slice(&SERVICE_TRNG.to_le_bytes());
        frame[12..16].copy_from_slice(&4u32.to_le_bytes());
        frame[16..20].copy_from_slice(&(wanted as u32).to_le_bytes());
        frame[20] = xor(&frame[..20]);
        scarlet::arch::clean_dcache_to_poc_range(self.buffer, FRAME_BYTES);

        // The message: frame head, request type, the buffer address low byte
        // first, an XOR of those six bytes, and the "valid" bit.
        let a = self.buffer_pa.to_le_bytes();
        let head = [0xbb, 0x04, a[0], a[1], a[2], a[3]];
        let check = xor(&head);
        let d0 = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let d1 = u32::from_le_bytes([head[4], head[5], check, 0x80]);
        // Drop anything a former request left in the reply FIFO.
        if (0..MAX_STALE).all(|_| self.receive().is_some()) {
            return Err(Error::StaleReplies);
        }
        io_fence();
        self.send(d0, d1)?;

        let start = time::current_time();
        let deadline = start + REPLY_TIMEOUT_US;
        let (r0, r1) = loop {
            if let Some(reply) = self.receive() {
                break reply;
            }
            if time::current_time() >= deadline {
                return Err(Error::ReplyTimeout {
                    d0: read(self.rx, RD_DATA0),
                    d1: read(self.rx, RD_DATA1),
                });
            }
            core::hint::spin_loop();
        };
        // The reply echoes the buffer address, most significant byte first,
        // in bytes 1 to 4.
        let echo = (r1 as u64) << 32 | r0 as u64;
        let echoed = [
            (echo >> 32) as u8,
            (echo >> 24) as u8,
            (echo >> 16) as u8,
            (echo >> 8) as u8,
        ];
        if echoed != a {
            return Err(Error::WrongAddress { d0: r0, d1: r1 });
        }

        io_fence();
        scarlet::arch::clean_invalidate_dcache_to_poc_range(self.buffer, FRAME_BYTES);
        io_fence();
        let frame = self.buffer();
        let word = |index: usize| {
            u32::from_le_bytes([
                frame[index * 4],
                frame[index * 4 + 1],
                frame[index * 4 + 2],
                frame[index * 4 + 3],
            ])
        };
        let size = word(5) as usize;
        if word(0) != PREAMBLE_RESPONSE
            || size > MAX_REQUEST
            || xor(&frame[..RESPONSE_FIXED + size]) != 0
        {
            println!(
                "[eic7700-trng] bad reply: {:02x?}",
                &frame[..RESPONSE_DATA.min(FRAME_BYTES)]
            );
            return Err(Error::BadFrame);
        }
        // What the SCPU reports in the number, service and status words is
        // not documented; anything unexpected is shown so a board run can
        // tell.
        if word(1) != number || word(2) != SERVICE_TRNG || word(3) != 0 || word(4) != 0 {
            println!(
                "[eic7700-trng] reply number {} service {} status {:#x}/{:#x} (sent {})",
                word(1),
                word(2),
                word(3),
                word(4),
                number
            );
        }
        let count = size.min(out.len());
        out[..count].copy_from_slice(&frame[RESPONSE_DATA..RESPONSE_DATA + count]);
        Ok(count)
    }

    fn dump(&self) {
        println!(
            "[eic7700-trng] tx fifo {:#x} err {:#x} int {:#x} lock {:#x}; rx fifo {:#x} err {:#x} int {:#x} lock {:#x}",
            read(self.tx, FIFO_STATUS),
            read(self.tx, MB_ERR),
            read(self.tx, INT_CTRL),
            read(self.tx, WR_LOCK),
            read(self.rx, FIFO_STATUS),
            read(self.rx, MB_ERR),
            read(self.rx, INT_CTRL),
            read(self.rx, WR_LOCK),
        );
    }
}

/// Runs one request, serialized, and counts failures. `probing` allows the
/// request before the source is ready, and gives up on any failure.
fn fetch(out: &mut [u8], probing: bool) -> Result<usize, Error> {
    let device = DEVICE.get().ok_or(Error::Unavailable)?;
    if BUSY.swap(true, Ordering::Acquire) {
        return Err(Error::Busy);
    }
    // Checked under BUSY, so no request follows one that gave up.
    if DEAD.load(Ordering::Acquire) || !(probing || READY.load(Ordering::Acquire)) {
        BUSY.store(false, Ordering::Release);
        return Err(Error::Unavailable);
    }
    let result = device.request(out);
    match &result {
        Ok(_) => {
            FAILURES.store(0, Ordering::Relaxed);
            if probing {
                READY.store(true, Ordering::Release);
            }
        }
        Err(error) => {
            let give_up = probing
                || matches!(error, Error::ReplyTimeout { .. } | Error::StaleReplies)
                || FAILURES.fetch_add(1, Ordering::Relaxed) + 1 >= MAX_FAILURES;
            if give_up {
                DEAD.store(true, Ordering::Release);
                device.dump();
            }
        }
    }
    BUSY.store(false, Ordering::Release);
    result
}

struct Trng;

impl EntropySource for Trng {
    fn name(&self) -> &'static str {
        "eic7700-trng"
    }

    fn read_entropy(&self, buffer: &mut [u8]) -> usize {
        match fetch(buffer, false) {
            Ok(count) => count,
            Err(error) => {
                if !matches!(error, Error::Busy | Error::Unavailable) {
                    println!("[eic7700-trng] request failed: {:?}", error);
                }
                0
            }
        }
    }

    fn is_available(&self) -> bool {
        READY.load(Ordering::Acquire) && !DEAD.load(Ordering::Acquire)
    }
}

fn probe(info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    let manager = DeviceManager::get_manager();
    let mut blocks = info
        .get_resources()
        .iter()
        .filter(|resource| resource.res_type == PlatformDeviceResourceType::MEM);
    let (Some(tx), Some(rx)) = (blocks.next(), blocks.next()) else {
        return Err("eic7700-trng: needs the two mailbox register blocks");
    };
    if tx.size()? < 0x20 || rx.size()? < 0x20 {
        return Err("eic7700-trng: mailbox registers do not fit the memory resources");
    }
    for index in 0..2 {
        let clock = manager.resolve_clk_by_index(info, index)?;
        clock
            .prepare_enable()
            .map_err(|_| "eic7700-trng: failed to enable a mailbox clock")?;
        // The clocks stay on for the kernel's life.
        core::mem::forget(clock);
    }
    let tx = scarlet::vm::ioremap(tx.start, tx.size()?)?;
    let rx = scarlet::vm::ioremap(rx.start, rx.size()?)?;

    // One page for the frames, which the SCPU reads and writes by physical
    // address. Never freed: the SCPU may still write it after a timeout.
    let page = scarlet::mem::page::ContiguousPages::new_below(1, 0xffff_ffff)
        .ok_or("eic7700-trng: buffer allocation failed")?;
    let buffer_pa = page.as_paddr();
    let buffer = page.as_ptr() as usize;
    core::mem::forget(page);
    if !(0x8000_0000..=0xffff_f000).contains(&buffer_pa) {
        return Err("eic7700-trng: buffer outside the security core's window");
    }

    println!(
        "[eic7700-trng] mailbox lock {:#x}, buffer {:#x}",
        read(tx, WR_LOCK),
        buffer_pa
    );
    write(tx, WR_LOCK, read(tx, WR_LOCK) | LOCK_U84);
    DEVICE.call_once(|| Device {
        tx,
        rx,
        buffer,
        buffer_pa: buffer_pa as u32,
    });

    let mut sample = [0u8; 32];
    let start = time::current_time();
    match fetch(&mut sample, true) {
        Ok(count) => println!(
            "[eic7700-trng] ready: {} bytes in {} us",
            count,
            time::current_time() - start
        ),
        Err(error) => {
            println!(
                "[eic7700-trng] the security core did not serve a request ({:?}); using timing jitter",
                error
            );
        }
    }
    Ok(())
}

fn remove(_info: &PlatformDeviceInfo) -> Result<(), &'static str> {
    Err("eic7700-trng: the entropy pool depends on it")
}

fn register() {
    // Registered before the jitter source, so the pool asks it first once
    // probe has found the mailbox.
    RandomManager::register_entropy_source(Arc::new(Trng));
    match JitterEntropy::new() {
        Some(source) => RandomManager::register_entropy_source(Arc::new(source)),
        None => println!("[eic7700-trng] the cycle counter varies too little to use"),
    }
    let driver =
        PlatformDeviceDriver::new("eic7700-trng", probe, remove, vec!["eswin,win2030-mailbox"])
            .with_probe_options(PlatformProbeOptions {
                deassert_resets: true,
                resolve_iommu: false,
                resolve_dma: false,
            });
    DeviceManager::get_manager().register_driver(Box::new(driver), DriverPriority::Standard);
}

scarlet::driver_initcall!(register);

#[used]
static SCARLET_DRIVER_EIC7700_TRNG_ANCHOR: fn() = force_link;

/// Keeps the initcall in the linked kernel.
#[inline(never)]
pub fn force_link() {}
