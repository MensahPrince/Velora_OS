// ============================================================
// this_core.rs
// What each of the processor's cores has for itself, and which one this is.
//
// Each core's TSS is at a different place in its segment table
// (src/gdt.rs), and `str` tells which: 7 cycles on a 7th generation Core.
// That works anywhere in the kernel, interrupts included, and leaves GS
// alone, where a Windows program has its thread's block. Only `syscall`'s
// entry, which has no register free to ask with, goes by GS, until it has
// saved the program's (src/entry.rs).
//
// The answer is good for as long as interrupts are off: after that, the
// thread may go on elsewhere.
// ============================================================

use crate::personality::Personality;
use core::arch::asm;
use core::sync::atomic::{AtomicPtr, AtomicU64};
use x86_64::structures::tss::TaskStateSegment;

/// The most cores that are used.
pub const MAX: usize = 64;

/// One core's. Aligned so that no two share a line of the cache.
#[repr(C, align(64))]
pub struct Block {
    /// The top of its thread's kernel stack, for `syscall` (`gdt::set_rsp0`).
    pub kernel_rsp: AtomicU64,
    /// Where `syscall`'s entry keeps the program's RSP for a moment.
    pub user_rsp: AtomicU64,
    pub tss: AtomicPtr<TaskStateSegment>,
    /// Its thread's: here so that a system call needn't lock the scheduler,
    /// which made them all 12% slower. Never null.
    pub personality: AtomicPtr<Personality>,
    /// How often its APIC's timer has interrupted.
    pub ticks: AtomicU64,
}

static BLOCKS: [Block; MAX] = [const {
    Block {
        kernel_rsp: AtomicU64::new(0),
        user_rsp: AtomicU64::new(0),
        tss: AtomicPtr::new(core::ptr::null_mut()),
        personality: AtomicPtr::new(&raw const crate::personality::velora::PERSONALITY as *mut Personality),
        ticks: AtomicU64::new(0),
    }
}; MAX];

/// This core's number: 0 for the one that Velora started on.
pub fn number() -> usize {
    let selector: u16;
    unsafe { asm!("str {0:x}", out(reg) selector, options(nomem, nostack, preserves_flags)) };
    crate::gdt::number_of(selector)
}

/// This core's block.
pub fn block() -> &'static Block {
    &BLOCKS[number()]
}

pub fn block_of(core: usize) -> &'static Block {
    &BLOCKS[core]
}
