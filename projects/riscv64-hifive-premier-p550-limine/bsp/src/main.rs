#![no_std]
#![no_main]

extern crate scarlet_modules;

// Reserve room for cargo-scarlet's post-link .scarlet_ksyms injection.
#[unsafe(link_section = ".scarlet_ksyms")]
#[used]
static _KSYM_PLACEHOLDER: [u64; 65536] = [0u64; 65536];

/// Entry from Limine, on the boot hart with Limine's stack and page tables.
#[unsafe(link_section = ".init")]
#[unsafe(no_mangle)]
pub extern "C" fn arch_start_kernel() -> ! {
    scarlet_modules::force_link();
    scarlet_modules::scarlet::arch::riscv64::boot::limine::limine_entry()
}
