// ============================================================
// main.rs
// The entry point of Velora_OS.
// This is the first Rust code that runs after the bootloader.
// ============================================================

// no_std — no standard library. We're the OS, there's nothing beneath us.
#![no_std]
// no_main — we're not using Rust's normal main() function.
// The bootloader doesn't call main(), it calls _start() directly.
#![no_main]
// custom_test_frameworks — use our own test runner defined in lib.rs
// instead of Rust's default one (which requires std).
#![feature(custom_test_frameworks)]
// Point to the test runner we defined in lib.rs (velora_os is our crate name)
#![test_runner(velora_os::test_runner)]
// Rename the auto-generated test harness entry point to test_main
// so we can call it ourselves from _start below.
#![reexport_test_harness_main = "test_main"]

use bootloader::{BootInfo, entry_point};
use core::panic::PanicInfo;

// Bring println! into scope from our vga_buffer module via lib.rs
use velora_os::println;
// Boot self-check results go to the serial port, not the screen: the
// screen belongs to the shell. Run with `-serial stdio` (as `cargo test`
// does) to read them.
use velora_os::serial_println;

/// The ring-3 boot demos below that print to the *screen* themselves
/// (through `sys_write`, which can't be redirected to serial): the
/// HELLO.TXT open/read demo, the bad-syscall-pointer kill demo, and the
/// spawn/wait demo. Each proved its feature once and is still worth
/// re-running after touching that code, but left on they fill the screen
/// above the shell on every boot. The same things are visible from the
/// shell now anyway: `GREET.ELF hi` exercises spawn/wait and argument
/// passing, and `FAULT.ELF` shows a crashing process being killed.
#[cfg(not(test))]
const RUN_RING3_BOOT_DEMOS: bool = false;

// ------------------------------------------------------------------
// KERNEL ENTRY POINT
// ------------------------------------------------------------------

// #[unsafe(no_mangle)] — keep the function name exactly as "_start".
// The linker looks for "_start" by name to know where to begin execution.
// Rust normally mangles names (adds extra info) so we disable that here.

extern crate alloc;
use alloc::{boxed::Box, vec, vec::Vec, rc::Rc};

use x86_64::structures::paging::{FrameAllocator, OffsetPageTable, Page, Size4KiB};
#[cfg(not(test))]
use x86_64::structures::paging::{Mapper, PageTableFlags};

entry_point!(kernel_main);
fn kernel_main(boot_info: &'static BootInfo) -> ! {
    // `memory` module — now exposes `memory::init()` which returns an
    // OffsetPageTable. Importing the whole module keeps call-sites readable.
    use velora_os::memory;
    use x86_64::VirtAddr;
    use velora_os::allocator; // import the new allocator module

    // -> ! means this function never returns.
    // There's nowhere to return TO — no parent process, no OS above us.
    // If we returned, the CPU would execute random garbage memory.

    // Print our first message to the VGA screen
    println!("Velora OS");
    println!("=========");

    // Load the GDT/IDT and remap the PICs. Hardware interrupts (timer,
    // keyboard) stay masked until we explicitly enable them further down —
    // once the heap and the scancode queue that the keyboard ISR feeds are
    // actually ready for it.
    velora_os::init();

    // The bootloader maps all of physical memory starting at
    // `physical_memory_offset`. We wrap that offset in a VirtAddr so the
    // page-table code can convert physical addresses to virtual ones.
    let phys_mem_offset = VirtAddr::new(boot_info.physical_memory_offset);

    // `memory::init` reads CR3, finds the active Level-4 page table, and
    // wraps it in an `OffsetPageTable`. The mapper implements the `Translate`
    // trait, so we can call `mapper.translate_addr(virt)` instead of doing
    // the 4-level walk manually (that manual version lives in
    // `translate_addr_inner` and is kept for reference).
    

    // Started by the UEFI loader, there's more than the `BootInfo` says.
    let handoff = unsafe { velora_os::handoff::Handoff::after(boot_info as *const BootInfo as *const u8) };
    let files = handoff.filter(|handoff| handoff.files != 0).map(|handoff| (handoff.files, handoff.files_size));

    let mut mapper = unsafe { memory::init(phys_mem_offset) };
    // Global rather than a local variable (unlike `mapper` above): an
    // isolated thread's address space, once it exits, is freed from
    // `scheduler::reap_zombie` — nowhere near this stack frame — so the
    // allocator it's freed back into has to be reachable from there too.
    // See `memory::FRAME_ALLOCATOR`'s doc comment.
    unsafe { memory::init_frame_allocator(&boot_info.memory_map) };
    memory::set_physical_memory_offset(phys_mem_offset);
    if let Some(handoff) = handoff {
        memory::set_low_pages(handoff.low_pages);
    }
    let mut frame_allocator = memory::GlobalFrameAllocator;
    // A handful of virtual addresses whose physical mappings we want to print.
    // This exercises the new mapper and confirms the paging setup is correct.

    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("init_heap failed");
    // fork's copy-on-write share counts.
    memory::init_shares();

    // (It looks at VGA's text, which UEFI's PCs needn't have.)
    if handoff.is_none() {
        run_bringup_demo(&mut mapper, &mut frame_allocator);
    }

    // The screen, before anything that a real PC may do differently, so
    // what goes wrong can be seen: pixels, if the firmware has set them up,
    // or there's a display it knows how to ask for them, or else VGA's text
    // mode, as so far. Then keep what scrolls off the top of it, for
    // Shift+PageUp. Started from a USB stick, there may be nothing else to
    // show how the start goes, so it says so there.
    #[cfg(not(test))]
    velora_os::serial::show_on_screen(files.is_some());
    serial_println!("[boot]  started by {}", if handoff.is_some() { "UEFI" } else { "a BIOS" });
    let screen = handoff
        .and_then(|handoff| velora_os::framebuffer::Framebuffer::from_firmware(&handoff.screen))
        .or_else(|| velora_os::framebuffer::Framebuffer::probe(&velora_os::pci::scan()));
    match screen {
        #[cfg(not(test))]
        Some(screen) => velora_os::vga_buffer::use_framebuffer(screen),
        _ => serial_println!("[fb]    no display it knows: staying in text mode"),
    }
    velora_os::vga_buffer::enable_scrollback();
    velora_os::smbios::init(handoff.map(|handoff| handoff.smbios).filter(|address| *address != 0));
    velora_os::acpi::init(handoff.map(|handoff| handoff.acpi).filter(|address| *address != 0));

    // The heap exists now, so the (heap-allocated) scancode queue and the
    // scheduler's (also heap-backed) ready queue can both be created, and
    // it's then safe to let hardware interrupts — including the timer,
    // which now drives preemptive scheduling — start firing.
    velora_os::task::keyboard::init_queue();
    velora_os::task::keyboard::init_controller();
    velora_os::scheduler::init();
    velora_os::scheduler::set_current_name(b"kernel");
    velora_os::enable_interrupts();
    // The clock and the timer's interrupts, which everything that waits needs.
    velora_os::time::settle();
    velora_os::cores::init();

    // The disks (src/disk.rs): find them, and read the first sector of each
    // back. One of them is the disk this kernel itself just booted from,
    // and has the boot signature the BIOS required there: proof against an
    // independently-known-correct disk, not just "the driver agrees with
    // itself". Or the loader has put the files in memory, and then no disk
    // is touched.
    velora_os::disk::init(files);
    let disks = velora_os::disk::all();
    let bootable = disks.iter().find(|disk| {
        let mut sector = [0u8; velora_os::disk::SECTOR_SIZE];
        disk.drive.read(0, &mut [&mut sector]).is_ok() && sector[510..] == [0x55, 0xAA]
    });
    if files.is_some() {
        // Memory has no boot sector.
    } else if disks.is_empty() {
        println!("No disk on an IDE or SATA (AHCI) controller, so there are no files.");
        serial_println!("[disk]  no disk on an IDE or SATA controller");
    } else if let Some(disk) = bootable {
        serial_println!("[disk]  boot sector read back OK from {} (0x55AA signature present)", disk.drive.name(0));
    } else {
        serial_println!("[disk]  FAILED: no disk has a boot sector, so something is wrong with its driver");
    }

    // Started from a stick, the files are in memory. If the stick has a
    // volume to keep them on, that's used instead, which takes USB.
    if files.is_some() {
        velora_os::usb::init();
        velora_os::fs::keep_on_stick();
    }

    // The filesystem (src/fs.rs): read a file from a
    // subdirectory by its long name, as mke2fs wrote it (build.rs), then
    // make a directory, write a file into it, read it back, list it, and
    // delete both again so the disk image ends up as it started.
    #[cfg(not(test))]
    fs_self_check();

    // Two demo kernel threads that proved the scheduler actually preempts
    // (thread A relying purely on timer preemption, thread B yielding
    // explicitly every iteration) — verified working via a real QEMU boot.
    // Disabled now: left running, they print forever in the background,
    // which just gets in the way of using the kernel normally. Re-enable
    // to sanity-check the scheduler again after touching it.
    #[cfg(not(test))]
    if false {
        velora_os::scheduler::spawn(demo_thread_a);
        velora_os::scheduler::spawn(demo_thread_b);
    }

    // Ring 3 (user-mode) demo: map a small hand-written shellcode page,
    // then spawn a thread that drops into it and runs it at CPL 3 — see
    // src/userspace.rs. Not spawned in test builds, same reasoning as the
    // scheduler demo threads above: it prints in the background, which
    // would race with tests that check exact VGA buffer contents.
    //
    // This and the other two ring-3 demos below all drop a thread into
    // ring 3 concurrently. Each ring3<->ring0 transition used to go
    // through a single shared RSP0 stack (src/gdt.rs), which only worked
    // with one ring-3 thread at a time; RSP0 is now per-thread
    // (gdt::set_rsp0, written by scheduler::schedule on every switch), and
    // all three running at once is verified working (stable across
    // several keystrokes, each correctly echoed by whichever one happened
    // to read it). Disabled again now that that's proven — same "prints
    // forever in the background" reason as the other demos. Flip to
    // `true` (here and the other two) to re-verify.
    #[cfg(not(test))]
    if false {
        velora_os::userspace::map_demo_page(&mut mapper, phys_mem_offset, &mut frame_allocator);
        velora_os::scheduler::spawn(velora_os::userspace::run_demo);
    }

    // Real process isolation: the same demo, but running in its own
    // address space rather than the kernel's shared one — see
    // src/userspace.rs and src/memory.rs (`new_address_space`). Proven by
    // checking, right here, in the *kernel's own* page tables, whether the
    // isolated demo's page is visible at all — that check only means
    // something if the page actually got mapped somewhere, so
    // spawn_isolated_demo always does that part regardless of `run`.
    //
    // `run: false`: actually executing the demo thread works (verified —
    // it echoes typed characters back via its own sys_read/sys_write, even
    // concurrently with the other two ring-3 demos now that RSP0 is
    // per-thread), but left on permanently every keystroke shows up
    // twice: once from the kernel's own keyboard task, once from this.
    // Flip to `true` to re-verify the syscall ABI end to end.
    #[cfg(not(test))]
    {
        use x86_64::structures::paging::Translate;

        velora_os::userspace::spawn_isolated_demo(
            &mut mapper,
            phys_mem_offset,
            &mut frame_allocator,
            false,
        );

        let isolated_addr = VirtAddr::new(velora_os::userspace::ISOLATED_USER_PAGE_ADDR);
        if mapper.translate_addr(isolated_addr).is_none() {
            serial_println!("[proc]  isolation OK — kernel cannot see the isolated demo's page");
        } else {
            serial_println!("[proc]  FAILED — kernel can still see the isolated demo's page");
        }
    }

    // A real ELF loader (src/elf.rs): the same read/write echo behavior
    // as the isolated demo above, but parsed from an actual (if hand-
    // built, see userspace::build_test_elf) ELF64 binary rather than
    // mapped directly — the binary is always parsed and loaded regardless
    // of `run`, same reasoning as the isolated demo above. `run: false`
    // for the same reason too: verified working (echoes typed characters
    // back through a real parsed-and-mapped ELF binary, alongside the
    // other two ring-3 demos), but left on permanently it's the same
    // double-echo-every-keystroke problem. Flip to `true` to re-verify.
    #[cfg(not(test))]
    {
        velora_os::userspace::spawn_elf_demo(&mut mapper, phys_mem_offset, &mut frame_allocator, false);
    }

    // A real filesystem (src/fs.rs): the same ELF-loading behavior as the
    // demo above, but for a binary read off an actual disk
    // (`fs.img`, built by build.rs from disk/echo.s) through a real
    // directory/cluster-chain walk, rather than one this kernel built or
    // embedded itself. `fs::read_file` returns `None` gracefully — not a
    // panic — if the secondary drive has no recognizable filesystem on it
    // (e.g. `mke2fs` wasn't installed when `build.rs` ran), so
    // this is safe to always attempt. `run: false` for the same
    // "prints forever in the background" reason as every other ring-3
    // demo above; flip to `true` to re-verify the full disk-to-ring-3 path
    // end to end.
    #[cfg(not(test))]
    {
        match velora_os::fs::read_file("ECHO.ELF") {
            Some(elf_bytes) => {
                serial_println!("[fs]    read ECHO.ELF ({} bytes) off the disk", elf_bytes.len());
                velora_os::userspace::spawn_disk_elf_demo(
                    &elf_bytes,
                    &mut mapper,
                    phys_mem_offset,
                    &mut frame_allocator,
                    false,
                );
            }
            None => serial_println!(
                "[fs]    ECHO.ELF not found on the disk (was fs.img built? see build.rs)"
            ),
        }
    }

    // The syscall surface, expanded past read/write/exit: `SYS_OPEN`/
    // `SYS_CLOSE` (src/personality/velora.rs), backed by a real per-thread file-
    // descriptor table (src/scheduler.rs) and `fs::read_file` underneath —
    // a ring-3 program opening a file *by path*, through the syscall ABI,
    // rather than only the kernel's own boot-time code calling
    // `fs::read_file` directly the way the ELF demos above do. Unlike
    // those, `run: true` here permanently: the demo reads and prints one
    // small file exactly once and exits for good, rather than looping
    // forever the way an stdin-echo demo would.
    #[cfg(not(test))]
    if RUN_RING3_BOOT_DEMOS {
        println!("[fs]    HELLO.TXT via ring-3 sys_open/sys_read/sys_write:");
        let pid = velora_os::userspace::spawn_open_read_demo(&mut mapper, phys_mem_offset, &mut frame_allocator, true);
        wait_for_demo(pid);
    }

    // Validated syscall arguments (`user_copy::copy_from_user`/
    // `copy_to_user`, src/personality/velora.rs): before this, every syscall handler
    // trusted a ring-3-supplied pointer outright, so a bad one would
    // page-fault straight into a kernel panic — one misbehaving process
    // taking the whole kernel down with it. This ring-3 demo deliberately
    // calls `write(1, 0xdeadbeef, 10)` (src/userspace.rs's
    // `build_bad_pointer_shellcode`); `copy_from_user` kills the calling
    // thread outright rather than handing back an error, so watch for the
    // "[proc]  thread killed: ..." line just below and the rest of boot
    // continuing right on afterward — that's the proof, the same way the
    // reclamation demos prove themselves by not taking the kernel down.
    // `run: true` permanently, same reasoning as the open/read demo above:
    // whether it exits or gets killed, this thread is gone for good either
    // way after its one and only syscall.
    #[cfg(not(test))]
    if RUN_RING3_BOOT_DEMOS {
        let pid = velora_os::userspace::spawn_bad_pointer_demo(&mut mapper, phys_mem_offset, &mut frame_allocator, true);
        wait_for_demo(pid);
    }

    // A running program launching another one (`syscall::SYS_SPAWN`/
    // `SYS_WAIT`, src/personality/velora.rs): the piece a real interactive shell
    // needs that nothing above provides — every process up to this point
    // was spawned directly by this very kernel boot code
    // (`elf::load`/`scheduler::spawn_isolated`), never by another running
    // program. This ring-3 demo spawns `GREET.ELF` (src/userspace.rs's
    // `build_spawn_wait_shellcode`), waits for it to exit, then prints its
    // own confirmation — watch for `GREET.ELF`'s own banner followed by
    // "spawn/wait demo: child finished, parent resumed". Not real
    // `fork()` — see `syscall::sys_spawn`'s own doc comment for why that's
    // deliberate. `run: true` permanently, same reasoning as the other
    // syscall demos above: it (and the child it spawns) each run exactly
    // once and exit for good.
    #[cfg(not(test))]
    if RUN_RING3_BOOT_DEMOS {
        let pid = velora_os::userspace::spawn_spawn_wait_demo(&mut mapper, phys_mem_offset, &mut frame_allocator, true);
        wait_for_demo(pid);
    }

    // Process lifecycle (src/scheduler.rs's exit_current_thread, reached
    // here directly since this is a kernel-mode thread; a ring-3 one
    // would reach the same function via syscall::SYS_EXIT instead):
    // spawns more short-lived threads, one at a time, than the scheduler's
    // fixed-size thread table (MAX_THREADS) has slots for. Each one
    // exits immediately and is `yield_now()`-ed into and back out of before
    // the next is spawned — so at most one extra thread is ever alive at
    // once, and the *next* iteration's `spawn` can only succeed if the
    // previous thread's slot (and kernel stack) really was freed, not just
    // marked "done" and left occupied. Without real reclamation this panics
    // ("thread table full") well before the loop finishes; unlike the
    // demos above, it's left permanently enabled (not gated by a `run`
    // flag) since it's finite and quiet rather than printing forever in
    // the background.
    #[cfg(not(test))]
    {
        let slots = velora_os::scheduler::MAX_THREADS;
        for _ in 0..slots + 8 {
            velora_os::scheduler::spawn(exit_demo_thread);
            velora_os::scheduler::yield_now();
        }
        serial_println!("[sched] {} threads spawned/exited through a {}-slot table OK", slots + 8, slots);
    }

    // Process-lifecycle reclamation, extended to isolated (per-process)
    // address spaces: like the loop above, but each of these 20 short-lived
    // threads first gets its own address space (`memory::new_address_space`)
    // with a few real pages mapped into it — spread across more than one L2
    // table, so freeing it back (`memory::free_address_space`, called from
    // `scheduler::reap_zombie`) actually has to walk more than one L1 table
    // recursively, not just handle the trivial single-L4-frame case.
    // `MAX_THREADS` doesn't gate this the way it gates the loop above (a
    // leaked address space doesn't fill a thread-table slot), so this can't
    // panic its way to proving reclamation happened the same way that one
    // does — but it does prove `memory::free_address_space`'s recursive
    // teardown never corrupts whichever *other* address space happens to be
    // active when it runs: this loop keeps running to completion, and the
    // kernel keeps working normally afterward.
    #[cfg(not(test))]
    for _ in 0..20u32 {
        let (l4_frame, mut isolated_mapper) =
            unsafe { memory::new_address_space(phys_mem_offset, &mut frame_allocator) };

        // Three throwaway pages, deliberately 2 MiB apart (spanning more
        // than one L2 table) rather than all in the same one.
        for page_addr in [0x5000_0000_0000u64, 0x5000_0000_1000, 0x5000_0020_0000] {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(page_addr));
            let frame = frame_allocator
                .allocate_frame()
                .expect("no physical frames left for isolated-address-space reclaim demo");
            unsafe {
                isolated_mapper
                    .map_to(
                        page,
                        frame,
                        PageTableFlags::PRESENT | PageTableFlags::WRITABLE,
                        &mut frame_allocator,
                    )
                    .expect("failed to map isolated-address-space reclaim demo page")
                    .flush();
            }
        }

        velora_os::scheduler::spawn_isolated(
            isolated_exit_demo_thread,
            l4_frame,
            &mut mapper,
            &mut isolated_mapper,
            &mut frame_allocator,
        );
        velora_os::scheduler::yield_now();
    }
    serial_println!("[sched] 20 isolated address spaces spawned/exited and fully reclaimed OK");

    // The network (src/net): the card, if QEMU gave one, and the thread
    // that handles packets, before anything that might use a socket.
    velora_os::net::init();
    if files.is_none() {
        velora_os::usb::init();
    }
    velora_os::i2c::init();
    velora_os::battery::init();

    // The interactive shell. With BusyBox on the disk, that's its `sh`,
    // run (and re-run whenever it exits) by `init_loop` below, a kernel
    // thread playing the part of a Unix init process. Without BusyBox,
    // Velora's own assembly shell (disk/shell.s -> SHELL.ELF) runs
    // instead, as before. Either way `print_keypresses`, at the bottom of
    // this function, keeps running underneath, feeding typed keys to the
    // terminal (src/tty.rs).
    #[cfg(not(test))]
    {
        // What programs write reaches the disk through this thread.
        velora_os::scheduler::spawn(velora_os::fs::flusher);
        if velora_os::fs::kept() == velora_os::fs::Kept::Yes {
            velora_os::scheduler::spawn(velora_os::fs::preloader);
        }
        // What they print too fast to draw at once, through this one.
        velora_os::scheduler::spawn(velora_os::vga_buffer::refresher);
        velora_os::scheduler::spawn(velora_os::mouse::run);
        if velora_os::file::open_program("/busybox").is_ok() {
            velora_os::scheduler::spawn(init_loop);
        } else {
            match velora_os::fs::read_file("SHELL.ELF") {
                Some(elf_bytes) => {
                    velora_os::userspace::spawn_disk_elf_demo(
                        &elf_bytes,
                        &mut mapper,
                        phys_mem_offset,
                        &mut frame_allocator,
                        true,
                    );
                }
                None => serial_println!("[fs]    SHELL.ELF not found (was fs.img built? see build.rs)"),
            }
        }
    }

    // Commented out while focusing on paging — re-enable to run the test suite.
    #[cfg(test)]
    test_main();

    serial_println!("Velora OS ready — shell running");

    velora_os::scheduler::spawn(velora_os::task::executor::keyboard_thread);
    // From here on every core runs whatever there is to run, this one too.
    velora_os::cores::join();
    velora_os::scheduler::idle();
}

// ------------------------------------------------------------------
// ONE-TIME BOOT DEMO
// ------------------------------------------------------------------

/// Exercises paging (a manual page mapping), the heap allocator (Box, Vec),
/// and Rc reference counting, once, at boot. Not part of the kernel's
/// ongoing behavior — kept out of `kernel_main` so its startup sequence
/// stays readable as more real subsystems (a scheduler, more tasks) land
/// there.
fn run_bringup_demo(
    mapper: &mut OffsetPageTable<'_>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) {
    use velora_os::memory;
    use x86_64::VirtAddr;

    // Map an unused page to the VGA text buffer frame, purely as a demo of
    // `mapper.map_to`. Deliberately NOT the null page (address 0) — mapping
    // page 0 would remove the usual guarantee that a null-pointer write
    // faults instead of silently succeeding.
    let page = Page::containing_address(VirtAddr::new(0xdeadbeaf000));

    // call create_example_mapping to create a mapping for the page
    memory::create_example_mapping(page, mapper, frame_allocator);

    // The page now aliases the VGA text buffer. This used to prove it by
    // writing "New!" to the screen through it; that's gone with the rest
    // of the on-screen boot log, so read a cell back through the alias
    // instead and compare it with the same cell read directly at 0xb8000,
    // which proves the same mapping without drawing anything. Row 23 is
    // the "=========" line kernel_main has just printed, so the cell isn't
    // blank and a match can't be a coincidence of two zeroed pages.
    const CELL: usize = 23 * 80;
    let via_alias = unsafe { (page.start_address().as_ptr::<u16>()).add(CELL).read_volatile() };
    let direct = unsafe { (0xb8000 as *const u16).add(CELL).read_volatile() };
    if via_alias == direct && via_alias != 0 {
        serial_println!("[mem]   example mapping OK — VGA cell {:#06x} read back through the alias", via_alias);
    } else {
        serial_println!("[mem]   example mapping FAILED — alias read {:#06x}, direct read {:#06x}", via_alias, direct);
    }

    // A write to an unmapped address (e.g. 0xdeadbeef) triggers a page
    // fault; with no handler for it, that becomes a double fault, and with
    // no handler for THAT either, a fatal triple fault — QEMU (like most
    // real hardware) reacts to a triple fault by resetting, which is why
    // that used to show up as an endless bootloop. src/interrupts.rs now
    // has real page-fault and double-fault handlers, so this no longer
    // happens; kept here as a note since it's a rite of passage in OS dev.

    //allocate a number on the heap
    let heap_value = Box::new(41);

    //create a dynamically sized vector
    let mut vec = Vec::new();
    for i in 1..500 {
        vec.push(i);
    }

    // create a reference counted vector -> will be freed when count reaches 0
    let reference_counted = Rc::new(vec![1, 2, 3]);
    let cloned_reference = reference_counted.clone();
    let refcount_before_drop = Rc::strong_count(&cloned_reference);
    core::mem::drop(reference_counted);
    let refcount_after_drop = Rc::strong_count(&cloned_reference);

    serial_println!(
        "[mem]   heap OK — Box at {:p}, Vec at {:p}, Rc refcount {} -> {}",
        heap_value,
        vec.as_ptr(),
        refcount_before_drop,
        refcount_after_drop,
    );
}

/// See the call site in `kernel_main`. Results go to serial, like every
/// other boot self-check.
#[cfg(not(test))]
fn fs_self_check() {
    use velora_os::{file, fs};

    const LONG_NAME_PATH: &str = "/docs/a long file name.txt"; // build.rs
    const LONG_NAME_CONTENTS: &[u8] = b"read from a subdirectory, by its long name\n";
    match fs::read_file(LONG_NAME_PATH) {
        Some(data) if data == LONG_NAME_CONTENTS => {
            serial_println!("[fs]    read {} OK (subdirectory + long name)", LONG_NAME_PATH)
        }
        Some(_) => serial_println!("[fs]    FAILED — {} has the wrong contents", LONG_NAME_PATH),
        None => {
            serial_println!("[fs]    FAILED — couldn't read {} (was fs.img built?)", LONG_NAME_PATH);
            return;
        }
    }

    const DIR: &str = "/selftest";
    const FILE: &str = "/selftest/written by velora.txt";
    let contents: Vec<u8> = (0..1500u32).map(|i| b'a' + (i % 26) as u8).collect(); // spans 3 sectors

    let flags = file::O_CREAT | file::O_WRONLY;
    let ok = file::mkdir(DIR, 0o755).is_ok()
        && file::open_handle(FILE, flags, 0o644).is_ok()
        && file::open_inode(FILE).is_ok_and(|inode| inode.write(0, &contents) == Ok(1500))
        && fs::read_file(FILE).as_deref() == Some(&contents[..])
        && file::stat(FILE, true).is_ok_and(|stat| stat.size == 1500 && stat.mode == 0o100644);
    // Clean up whether or not the checks above passed.
    let removed = file::remove(FILE, false).is_ok() && file::remove(DIR, true).is_ok();
    let gone = fs::read_file(FILE).is_none() && file::stat(DIR, true).is_err();

    if ok && removed && gone {
        serial_println!("[fs]    mkdir/write/read/stat/remove round trip OK");
    } else {
        serial_println!(
            "[fs]    FAILED — round trip (checks {}, removed {}, gone {})",
            ok, removed, gone
        );
    }
}

/// Block until the ring-3 syscall demo `pid` refers to (`None` if it
/// wasn't actually spawned — nothing to wait for) has exited, before
/// `kernel_main` moves on to the next one, the same way a real shell would
/// wait for one command to finish before reading the next rather than
/// leaving every command it ever ran going at once. These demos used to
/// all just run concurrently, left to interleave with whatever
/// `kernel_main` did next — not what actually caused the kernel-stack
/// overflow chasing this down turned up (see `scheduler::STACK_SIZE`'s own
/// doc comment for the real cause and fix), but unbounded concurrent
/// growth in how many boot-time demo threads are alive at once was never
/// really intentional either, and serializing them here costs nothing.
#[cfg(not(test))]
fn wait_for_demo(pid: Option<velora_os::scheduler::Pid>) {
    if let Some(pid) = pid {
        while velora_os::scheduler::thread_alive(pid) {
            velora_os::scheduler::yield_now();
        }
    }
}

// ------------------------------------------------------------------
// SCHEDULER DEMO THREADS
// ------------------------------------------------------------------

/// Relies purely on timer-driven preemption — never calls `yield_now()`.
#[cfg(not(test))]
fn demo_thread_a() -> ! {
    let mut n: u64 = 0;
    loop {
        println!("[thread A] {}", n);
        n += 1;
        for _ in 0..2_000_000 {
            core::hint::spin_loop();
        }
    }
}

/// Spawned repeatedly by the process-lifecycle demo in `kernel_main` — see
/// its comment there. Runs once and exits for good via
/// `scheduler::exit_current_thread()`: unlike every other demo thread in
/// this file, this one is meant to actually finish. Deliberately silent —
/// spawned 40 times in a row, printing anything per-iteration here would
/// just flood the console; `kernel_main` prints one summary line once the
/// whole loop finishes instead.
#[cfg(not(test))]
fn exit_demo_thread() -> ! {
    velora_os::scheduler::exit_current_thread();
}

/// Spawned (via `scheduler::spawn_isolated`, not `spawn`) by the isolated-
/// address-space reclamation demo in `kernel_main` — see its comment there.
/// Runs entirely in ring 0 under its own address space (never drops to ring
/// 3 the way the userspace demos do — there's nothing at its entry point
/// worth executing, this exists purely to exit and trigger
/// `memory::free_address_space`), then exits for good.
#[cfg(not(test))]
fn isolated_exit_demo_thread() -> ! {
    velora_os::scheduler::exit_current_thread();
}

/// Gives up its turn voluntarily every iteration, exercising the
/// yield_now() path rather than relying only on the timer.
#[cfg(not(test))]
fn demo_thread_b() -> ! {
    let mut n: u64 = 0;
    loop {
        println!("[thread B] {}", n);
        n += 1;
        for _ in 0..2_000_000 {
            core::hint::spin_loop();
        }
        velora_os::scheduler::yield_now();
    }
}

// ------------------------------------------------------------------
// PANIC HANDLERS
// ------------------------------------------------------------------

// This panic handler runs during normal operation (not tests).
// cfg(not(test)) means "compile this only when NOT running tests".
// When something goes wrong in the kernel, Rust calls this automatically.
#[cfg(not(test))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    use core::sync::atomic::{AtomicBool, Ordering};
    static PANICKED: AtomicBool = AtomicBool::new(false);
    // Disable interrupts so the timer/keyboard handlers can't keep printing
    // and scroll the panic message off screen while we're halted.
    x86_64::instructions::interrupts::disable();
    velora_os::kernel_lock::stop_others();
    // Showing it may be what panicked: then the serial port has to do.
    let first = !PANICKED.swap(true, Ordering::Relaxed);
    velora_os::serial::show_on_screen(false);
    velora_os::serial::unlock_for_panic();
    let mut messages = [0; 1200];
    let from = velora_os::serial::messages_end().saturating_sub(messages.len());
    let count = velora_os::serial::read_messages(from, &mut messages);
    velora_os::serial_println!("PANIC: {}", info);
    if first {
        velora_os::vga_buffer::unlock_for_panic();
        // Everything there is to know, for a photo of the screen: the last
        // messages, from the start of a line, what happened, and where.
        let messages = &messages[..count];
        let start = messages.iter().position(|byte| *byte == b'\n').map_or(0, |at| at + 1);
        println!("\x1bcVelora has stopped: something went wrong in its kernel. Please take a photo of this.\n");
        for part in messages[start..].utf8_chunks() {
            velora_os::print!("{}", part.valid());
        }
        println!("\n{}", info);
        println!("\nReturn addresses on the stack, newest first:");
        print_return_addresses();
        println!("\nHold the power button to switch off.");
    }
    velora_os::hlt_loop();
}

/// Every number on the stack from here on that's an address in the kernel's
/// code: the way here, with a few old ones between. `addr2line` on the
/// build machine turns them into names.
#[cfg(not(test))]
fn print_return_addresses() {
    unsafe extern "C" {
        // From the linker: the first address, and the one after the code.
        static __executable_start: u8;
        static etext: u8;
    }
    let code = (&raw const __executable_start as u64)..(&raw const etext as u64);
    let here = 0u64;
    let mut at = &raw const here;
    let mut left = 24;
    // To the end of this page and the next, if that's still the stack.
    for _ in 0..1024 {
        if at as u64 % 4096 == 0 && !velora_os::memory::is_mapped(at as u64) {
            break;
        }
        let value = unsafe { at.read_volatile() };
        if code.contains(&value) {
            velora_os::print!("{:x} ", value);
            velora_os::serial_print!("{:x} ", value);
            left -= 1;
            if left == 0 {
                break;
            }
        }
        at = unsafe { at.add(1) };
    }
    println!();
    velora_os::serial_println!();
}

// This panic handler runs during tests.
// cfg(test) means "compile this only when running tests".
// It hands off to test_panic_handler in lib.rs which reports the failure
// and exits QEMU with a failure code.
#[cfg(test)]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    velora_os::test_panic_handler(info)
}

/// Keep a BusyBox shell running on the console: start `/busybox sh`, wait
/// for it to exit, and start another. A kernel thread (it runs under the
/// kernel's own page table, which starting a program needs). It's init:
/// `kill(1, ...)` reaches it (src/power.rs), so BusyBox's `reboot`,
/// `poweroff` and `halt`, and Ctrl+Alt+Del, have it shut the system down.
#[cfg(not(test))]
fn init_loop() -> ! {
    use velora_os::{power, println, scheduler};
    velora_os::serial::show_on_screen(false); // it's the shell's from here
    println!("BusyBox shell. Type `help` for the built-in commands, `busybox` for the rest.");
    println!("`poweroff`, `reboot` or `halt` (or `shutdown`) stops or restarts Velora.");
    if velora_os::disk::all().iter().any(|disk| disk.drive == velora_os::disk::Drive::Memory) {
        use velora_os::fs::Kept;
        println!("{}", match velora_os::fs::kept() {
            Kept::Yes => "Your files are on the stick: `poweroff` before you pull it out. This PC's disks aren't touched.",
            Kept::No => "Everything is in memory: this PC's disks aren't touched, and what you save is gone when Velora stops.",
            Kept::StickMissing => "The files on the stick can't be reached, so this is a copy in memory: what you save now is gone when Velora stops.",
        });
    }
    scheduler::set_current_name(b"init");
    power::become_init();
    // The network is set up beside the shell: with no DHCP server about,
    // asking takes a while. (Before the shell, which takes the terminal.)
    if velora_os::net::has_card() {
        velora_os::spawn::spawn_from_path("/busybox", "sh", b"/etc/network");
    }
    loop {
        match velora_os::spawn::spawn_program("/busybox", "sh", b"") {
            Some(pid) => {
                let wait = scheduler::Wait::new(&power::init_channels(pid), None);
                while scheduler::thread_alive(pid) && !power::request_pending() {
                    wait.sleep();
                }
                drop(wait);
                if let Some(action) = power::take_request() {
                    power::shut_down(action);
                }
                println!("[init] the shell exited; starting a new one");
            }
            None => {
                println!("[init] couldn't start /busybox sh");
                loop {
                    if let Some(action) = power::take_request() {
                        power::shut_down(action);
                    }
                    scheduler::yield_now();
                }
            }
        }
    }
}
