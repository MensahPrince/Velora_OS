// ============================================================
// spawn.rs
// Starting a program from a file, as a new process, for the kernel itself
// and for Velora's own `spawn` (src/personality/velora.rs).
// ============================================================

use crate::{elf, memory, scheduler};
use alloc::vec::Vec;

/// The kernel-CR3-only part of `sys_spawn`: look `path` up on disk, parse
/// it as an ELF, and spawn a new isolated ring-3 thread running it. Split
/// out so `sys_spawn` can bracket the whole thing in exactly one CR3
/// switch out to the kernel's own address space and back, rather than the
/// file lookup, the ELF parse, and the actual spawn each separately
/// reasoning about which table needs to be active.
/// Start the program at `path` as a new process (argv[0] is `path`, then
/// each space-separated word of `args`), for kernel code such as the boot
/// sequence's init loop. Must be called with the kernel's page table
/// active. The new process becomes the terminal's foreground group.
///
/// `name` is the program's argv[0] (`sh` for `/busybox`, so it's a shell
/// by name to `ps` and `pidof`, as on Linux).
pub fn spawn_program(path: &str, name: &str, args: &[u8]) -> Option<scheduler::Pid> {
    // The terminal before it can run: a shell that finds it has none goes on
    // without job control.
    start(path, name, args, crate::tty::give_to_session)
}

/// The environment a program started by Velora's own `spawn` gets: where
/// to find programs, the home directory, and what kind of terminal this
/// is (one that understands the Linux console's escape sequences: see
/// src/vga_buffer.rs), showing UTF-8.
pub const DEFAULT_ENVIRONMENT: &[&[u8]] = &[b"PATH=/bin:/:/apps/bin", b"HOME=/root", b"TERM=linux", b"LANG=C.UTF-8", b"PWD=/"];

/// That, and COLORTERM on a screen that shows any colour: how Neovim, tmux
/// and others know they can use them.
fn default_environment() -> &'static [&'static [u8]] {
    const WITH_COLOURS: [&[u8]; DEFAULT_ENVIRONMENT.len() + 1] = {
        let mut all: [&[u8]; DEFAULT_ENVIRONMENT.len() + 1] = [b"COLORTERM=truecolor"; DEFAULT_ENVIRONMENT.len() + 1];
        let mut i = 0;
        while i < DEFAULT_ENVIRONMENT.len() {
            all[i] = DEFAULT_ENVIRONMENT[i];
            i += 1;
        }
        all
    };
    if crate::vga_buffer::true_colour() { &WITH_COLOURS } else { DEFAULT_ENVIRONMENT }
}

pub fn spawn_from_path(path: &str, argv0: &str, args: &[u8]) -> Option<scheduler::Pid> {
    start(path, argv0, args, |_| ())
}

/// Start it, with `before` done to the new process before it can run.
///
/// Call this with interrupts on: it reads files. Whoever has the disk at the
/// time may be asleep, and is only woken if the timer can come.
fn start(path: &str, argv0: &str, args: &[u8], before: impl FnOnce(scheduler::Pid)) -> Option<scheduler::Pid> {
    // It has to be a program the caller may run, not only read. Unlike
    // `execve`, set-user-ID means nothing here: it runs as the caller.
    crate::file::access(path, crate::cred::EXECUTE as u64, true, true).ok()?;
    let data = crate::fs::read_file(path)?;
    let physical_memory_offset = memory::physical_memory_offset();
    // argv: `argv0`, then each space-separated word of `args`.
    let argv: Vec<&[u8]> = core::iter::once(argv0.as_bytes())
        .chain(args.split(|&b| b == b' ').filter(|w| !w.is_empty()))
        .collect();
    let start = elf::StartInfo { argv: &argv, envp: default_environment(), execfn: path.as_bytes(), credentials: crate::cred::current() };
    let program = elf::ElfFile::new(elf::Source::Bytes(&data));
    let personality = crate::personality::of(program.header())?;
    let (mut isolated_mapper, loaded) = (personality.load)(&program, args, &start).ok()?;

    // No long-lived mapper of its own to reach for here, unlike
    // kernel_main — memory::current_mapper builds one fresh over whatever
    // table is already active (which this function requires to be the
    // kernel's own, per sys_spawn's CR3 switch above).
    let mut kernel_mapper = unsafe { memory::current_mapper(physical_memory_offset) };
    let brk_start = loaded.brk_start;
    let exe = crate::file::open_program(path).ok().map(|(_, _, exe)| exe);
    // Interrupts off from starting the process until it's set up, so it
    // can't run before then. Nothing in here may wait for anything.
    x86_64::instructions::interrupts::without_interrupts(|| {
        let pid = scheduler::spawn_user(
            loaded.entry,
            loaded.stack_top,
            loaded.args_ptr,
            loaded.args_len,
            loaded.page_table,
            personality,
            &mut kernel_mapper,
            &mut isolated_mapper,
            &mut memory::GlobalFrameAllocator,
        )?;
        scheduler::set_gs_base_of(pid, loaded.gs_base);
        scheduler::set_regions_of(pid, loaded.regions);
        scheduler::init_user_memory(pid, brk_start, memory::MMAP_BASE);
        scheduler::set_identity_of(pid, scheduler::Identity::new(path.as_bytes(), &argv));
        if let Some(exe) = exe {
            scheduler::set_exe_of(pid, exe);
        }
        before(pid);
        Some(pid)
    })
}
