//! RAM diagnostics for the `diag` build: static footprint and stack
//! high-water mark via stack painting.
//!
//! There is no heap allocator in the firmware yet, so heap figures are
//! reported as `n/a`. When `esp-alloc` lands (needed for Wi-Fi), extend
//! `report` with its used/free counters using the same `MEM` line format so
//! VERIFICATION.md MEM-* checks keep working unchanged.
//!
//! Symbols come from esp-hal's linker scripts (`stack.x`, `rwdata.x`): the
//! stack occupies `[_stack_end, _stack_start)` and grows down from
//! `_stack_start`.

use esp_println::println;

extern "C" {
    static _stack_start: u32;
    static _stack_end: u32;
    static _data_start: u32;
    static _bss_end: u32;
}

const PAINT: u32 = 0xA5A5_5A5A;
/// `__stack_chk_guard` lives at `_stack_end + 60`; never paint over it.
const GUARD_BYTES: usize = 64;
/// Leave this much below the live stack pointer untouched while painting.
const SP_MARGIN: usize = 512;

fn addr(sym: &u32) -> usize {
    sym as *const u32 as usize
}

fn stack_top() -> usize {
    // SAFETY: only the symbol's address is taken, never its value.
    unsafe { addr(&_stack_start) }
}

fn stack_floor() -> usize {
    // SAFETY: as above.
    unsafe { addr(&_stack_end) + GUARD_BYTES }
}

#[inline(always)]
fn current_sp() -> usize {
    let sp: usize;
    // SAFETY: reads the stack pointer register only.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) sp) };
    sp
}

/// Fill the unused part of the stack with a marker. Call once, early.
pub fn paint_stack() {
    let end = current_sp().saturating_sub(SP_MARGIN) & !3;
    let mut p = stack_floor();
    while p < end {
        // SAFETY: `[floor, sp - margin)` is unused stack memory (word-aligned).
        unsafe { core::ptr::write_volatile(p as *mut u32, PAINT) };
        p += 4;
    }
}

/// Deepest stack use since `paint_stack`, in bytes from the stack top.
pub fn stack_high_water() -> usize {
    let top = stack_top();
    let mut p = stack_floor();
    // SAFETY: reading words inside the stack region.
    while p < top && unsafe { core::ptr::read_volatile(p as *const u32) } == PAINT {
        p += 4;
    }
    top - p
}

pub fn stack_total() -> usize {
    stack_top() - stack_floor()
}

/// `.data` + `.bss` (includes the 48 000-byte framebuffer).
pub fn static_bytes() -> usize {
    // SAFETY: addresses only.
    unsafe { addr(&_bss_end) - addr(&_data_start) }
}

/// One `MEM` log line, parsed by the VERIFICATION.md MEM-* checks.
pub fn report(phase: &str) {
    let hwm = stack_high_water();
    let total = stack_total();
    println!(
        "MEM phase={phase} static={} stack_total={total} stack_hwm={hwm} stack_free={} heap=n/a",
        static_bytes(),
        total.saturating_sub(hwm),
    );
}
