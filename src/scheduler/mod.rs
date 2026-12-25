// ============================================================
// scheduler/mod.rs
// A preemptive, round-robin scheduler for kernel threads.
//
// This sits *underneath* the cooperative async executor (src/task/), not
// in place of it: threads here have their own real stacks and can be
// interrupted mid-instruction by the timer, the way "real" OS scheduling
// works. In this kernel, the async executor just runs as the body of one
// thread (`task::executor::keyboard_thread`) — its `print_keypresses` task and
// friends keep working exactly as before, just now preemptible like everything
// else.
//
// Every core of the processor runs threads, from one queue: whichever is next
// goes to whichever core is free, or asks first. Only one core at a time is in
// here, or anywhere in the kernel (src/kernel_lock.rs), and a core keeps the
// lock through a switch, so a thread that's been switched away from is really
// off its stack before another core can take it.
//
// Threads are ring 0 only by default, but a thread can instead be given its
// own address space (`spawn_isolated`) — a genuinely separate set of page
// tables, not just a lower privilege level — which `schedule()` switches
// CR3 to whenever that thread runs. See src/userspace.rs for what actually
// runs inside one.
// ============================================================

mod context;

use core::sync::atomic::Ordering;
use crate::error::Error;
use alloc::string::String;
use x86_64::registers::model_specific::{FsBase, GsBase};
use crate::gdt;
use crate::kernel_lock;
use crate::memory;
use crate::this_core;
use alloc::alloc::Layout;
use alloc::vec::Vec;
use alloc::sync::Arc;
use spin::Mutex;
use x86_64::{
    VirtAddr,
    instructions::interrupts,
    registers::control::Cr3,
    structures::paging::{
        FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
    },
};

/// How many kernel threads can exist at once, including the boot thread
/// (id 0). Fixed-size rather than a growable map so nothing here needs to
/// allocate (or worry about a container reshuffling memory) while a switch
/// is in flight. No more than 256: a pid has 8 bits for the slot
/// (`pack_pid`).
pub const MAX_THREADS: usize = 256;

/// Bumped from the original 16 KiB, which was plenty for the simple demo
/// threads this kernel spawned early on (a loop, a println!, a spin-wait)
/// but not for `syscall::sys_spawn`: that's the first syscall to run
/// `elf::load` from *inside* a thread's own 16 KiB kernel stack rather
/// than from `kernel_main`'s own much larger one (every earlier ELF-
/// loading demo called it directly from there) — and in an unoptimized
/// debug build, `dispatch -> sys_spawn -> spawn_from_path -> elf::load`'s
/// own (non-recursive, but many-frames-deep) call chain measured out to
/// over 20 KiB of stack on its own, overflowing straight past the bottom
/// of the 16 KiB stack into whatever unmapped memory happened to sit
/// below it — silently corrupting state until something (usually a page
/// fault escalating to a double fault, since there's no guard page here)
/// finally noticed. 64 KiB leaves real headroom for that and deeper call
/// chains like it. A multiple of 4096: stacks are allocated page-aligned
/// (see `spawn`), which `spawn_isolated` relies on to map a precise,
/// non-overlapping range of whole pages into an isolated address space.
const STACK_SIZE: usize = 64 * 1024;

pub type ThreadId = usize;

/// Where a process's heap ends and its `mmap` region starts. The pages
/// themselves live in its page table, which is also the record of which
/// addresses are in use (`memory::find_free_range`), and are freed with
/// the rest of its address space when it exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserMemory {
    /// First page boundary above the program's segments: the heap's floor.
    pub brk_start: u64,
    /// Current end of the heap (`brk`). Pages are mapped up to it, rounded
    /// up to a whole page.
    pub brk: u64,
    /// Bottom of the `mmap` region, where `mmap` looks for free space
    /// first; 0 for a process without one.
    pub mmap_base: u64,
}

impl UserMemory {
    const EMPTY: UserMemory = UserMemory { brk_start: 0, brk: 0, mmap_base: 0 };
}

/// The running thread's `UserMemory`.
pub fn current_user_memory() -> UserMemory {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        state.threads[state.current()].as_ref().map_or(UserMemory::EMPTY, |t| t.user_memory)
    })
}

/// Replace the running thread's `UserMemory`.
pub fn set_current_user_memory(memory: UserMemory) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        if let Some(thread) = state.threads[current].as_mut() {
            thread.user_memory = memory;
        }
        sync_group(state, current, false);
        // And a process that shares its memory without being a thread of
        // it (`vfork`).
        let Some(table) = state.threads[current].as_ref().and_then(|t| t.page_table) else { return };
        for thread in state.threads.iter_mut().flatten().filter(|t| t.page_table == Some(table)) {
            thread.user_memory = memory;
        }
    })
}

/// Whether the child `pid` made by `vfork` is still in its parent's memory:
/// it hasn't ended or called `execve`. Either wakes `exit_channel(pid)`.
pub fn vfork_child_busy(pid: Pid) -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        slot_of(state, pid).and_then(|slot| state.threads[slot].as_ref()).is_some_and(|thread| thread.vfork)
    })
}

/// The running thread is done with its parent's memory, if it was in it.
fn vfork_done(state: &mut SchedulerState) {
    let current = state.current();
    let pid = pack_pid(current, state.slot_generations[current]);
    if state.threads[current].as_mut().is_some_and(|thread| core::mem::take(&mut thread.vfork)) {
        wake_channel(state, exit_channel(pid));
    }
}

/// Claim the addresses for a mapping the running thread is about to make,
/// so another thread of its process mapping at the same time isn't handed
/// them before the pages are there. `pick` chooses the start, given a
/// `busy(start, end)` that returns the end of a range another thread
/// sharing this address space has claimed and overlaps `[start, end)`, or
/// None; it runs with the scheduler locked (and interrupts off), so it
/// must only read page tables. The claim, `length` bytes from the start
/// chosen, lasts until `finish_mmap`. Returns the start, or None if
/// `pick` found none.
pub fn claim_mmap(length: u64, pick: impl FnOnce(&mut dyn FnMut(u64, u64) -> Option<u64>) -> Option<u64>) -> Option<u64> {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let table = state.threads[current].as_ref()?.page_table;
        let (threads, top) = (&state.threads, state.top);
        let mut busy = |start: u64, end: u64| {
            threads[..top].iter().enumerate().find_map(|(slot, thread)| {
                let thread = thread.as_ref()?;
                let (from, to) = thread.mmap_claim?;
                (slot != current && thread.page_table == table && from < end && start < to).then_some(to)
            })
        };
        let start = pick(&mut busy)?;
        state.threads[current].as_mut()?.mmap_claim = Some((start, start.checked_add(length)?));
        Some(start)
    })
}

/// The running thread is done mapping: drop its `claim_mmap` claim.
pub fn finish_mmap() {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        if let Some(thread) = state.threads[current].as_mut() {
            thread.mmap_claim = None;
        }
    })
}

/// Set up `pid`'s heap to start at `brk_start` and its `mmap` region at
/// `mmap_base`, right after spawning it. Does nothing if `pid` is gone.
pub fn init_user_memory(pid: Pid, brk_start: u64, mmap_base: u64) {
    interrupts::without_interrupts(|| {
        let (slot, generation) = unpack_pid(pid);
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        if slot < MAX_THREADS && state.slot_generations[slot] == generation {
            if let Some(thread) = state.threads[slot].as_mut() {
                thread.user_memory = UserMemory { brk_start, brk: brk_start, mmap_base };
            }
        }
    })
}

/// The page table the running thread runs under: its own, if it's an
/// isolated process, otherwise the kernel's.
pub fn current_page_table() -> PhysFrame {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        state.threads[state.current()]
            .as_ref()
            .and_then(|t| t.page_table)
            .unwrap_or(state.kernel_page_table)
    })
}

/// The 512-byte `fxsave`/`fxrstor` area (see `Thread::fpu_state`), which
/// the CPU requires to be 16-byte aligned.
#[repr(C, align(16))]
struct FpuState([u8; 512]);

impl FpuState {
    /// The state a fresh thread starts with: what `fninit` would give
    /// (x87 control word 0x037F) and the default SSE control register
    /// (MXCSR 0x1F80, every floating-point exception masked). All zeros
    /// would unmask them, so ordinary arithmetic like 1.0/3.0 would fault.
    const fn new() -> Self {
        let mut area = [0u8; 512];
        area[0] = 0x7F;
        area[1] = 0x03;
        area[24] = 0x80;
        area[25] = 0x1F;
        FpuState(area)
    }

    fn save(&mut self) {
        unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) self.0.as_mut_ptr(), options(nostack)) };
    }

    fn restore(&self) {
        unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) self.0.as_ptr(), options(nostack)) };
    }
}

struct Thread {
    /// Saved RSP. Only meaningful while this thread is *not* the one
    /// currently running — `schedule()` updates it right before switching
    /// away, and it becomes stale (and unused) the moment this thread is
    /// resumed.
    stack_pointer: u64,
    /// The thread's dedicated stack — read back by `reap_zombie()`, once
    /// this thread has exited, to free it.
    stack_base: *mut u8,
    stack_size: usize,
    /// Consumed once, by `thread_trampoline`, the first time this thread
    /// runs. `None` for the boot thread (id 0), which doesn't run through
    /// the trampoline — it's already executing when `init()` registers it.
    entry: Option<fn() -> !>,
    /// `Some(l4_frame)` for a thread spawned via `spawn_isolated` — its own
    /// dedicated address space, switched to via CR3 whenever this thread
    /// runs. `None` means "the shared kernel address space every ordinary
    /// thread uses" (`SchedulerState::kernel_page_table`).
    page_table: Option<PhysFrame>,
    /// The fixed top of this thread's own kernel-mode stack — unlike
    /// `stack_pointer`, this never changes once the thread is spawned.
    /// `schedule()` writes it into the TSS's RSP0 field
    /// (`gdt::set_rsp0`) on every switch, for every thread, not just
    /// ring-3-capable ones: harmless for a thread that never enters ring 3
    /// (RSP0 just goes unused for it), but means each thread that *does*
    /// gets its own privilege-transition stack instead of every ring-3
    /// thread sharing one — see the module docs on `gdt::set_rsp0` for why
    /// that sharing was a real bug. `0` for the boot thread (id 0), which
    /// has no kernel-allocated stack of its own and is never expected to
    /// enter ring 3.
    kernel_stack_top: u64,
    /// The FS segment base (IA32_FS_BASE), which a Linux program's C
    /// library points at its thread-local storage via `arch_prctl`
    /// (src/personality/linux/mod.rs). Each thread has its own, so `schedule()` saves the
    /// outgoing thread's and loads the incoming one's on every switch. The
    /// kernel itself never uses FS.
    fs_base: u64,
    /// The GS segment base, likewise: a Windows program finds its thread's
    /// own block there (src/personality/windows/mod.rs). The kernel doesn't
    /// use GS either.
    gs_base: u64,
    /// This thread's x87/SSE register state, saved with `fxsave` when it's
    /// switched away from and restored with `fxrstor` when it's switched
    /// back to. The kernel is built soft-float and never touches these
    /// registers, but user programs do (a C library's memset and printf
    /// use SSE), and without this one program's values would leak into,
    /// and corrupt, another's. Kept inline rather than boxed: a switch can
    /// happen under a process's page table, which doesn't map the heap.
    fpu_state: FpuState,
    /// Which system its program is for (src/personality/mod.rs).
    personality: &'static Personality,
    /// A Linux program's heap and anonymous-memory bookkeeping (see
    /// `UserMemory` and src/personality/linux/mod.rs). All zero for anything else.
    user_memory: UserMemory,
    /// The addresses an `mmap` this thread is in the middle of has
    /// claimed (`claim_mmap`), as `[start, end)`.
    mmap_claim: Option<(u64, u64)>,
    /// This thread's own open files (`syscall::SYS_OPEN`/`SYS_READ`/
    /// `SYS_CLOSE`) — per-thread rather than one shared table, so an
    /// isolated process can't see or exhaust another's file descriptors,
    /// matching the isolation this kernel already enforces for memory.
    /// Each `Some` slot's index (offset by `FIRST_FILE_FD`) *is* the fd a
    /// ring-3 caller was handed back. Dropped automatically — freeing
    /// whatever `Vec` each open file buffered — when `Thread` itself is
    /// dropped at the end of `reap_zombie`, by which point CR3 is already
    /// forced back to the shared kernel table (see that function), so the
    /// heap these `Vec`s are backed by is guaranteed mapped.
    ///
    /// The table itself is shared by the process's threads, as Linux's
    /// `files_struct` is (`fork` copies it). `None` until first used.
    open_files: Option<SharedFiles>,
    /// Current working directory, as an absolute path; empty means the
    /// root. Relative paths start from it (`fs::walk`).

    cwd: String,
    /// The file its program came from (/proc/<pid>/exe): empty if none.
    exe: String,
    /// Which of the process's addresses are taken, if its system keeps
    /// account of that (src/regions.rs). Its threads share it.
    regions: Option<Arc<spin::Mutex<Regions>>>,
/// Where its paths start (`chroot`), as a path from the real root;
    /// empty for the real root itself. The current directory is kept as a
    /// path from the real root too.
    root: String,
    /// Whether others of its user may look into it (PR_SET_DUMPABLE).
    dumpable: bool,
    /// The permissions new files don't get (`umask`).
    umask: u16,
    /// Who it acts as (src/cred.rs). Each thread has its own, as on Linux.
    credentials: Credentials,
    /// The process that started this one (by `fork`, or Velora's
    /// `spawn`), which `wait4` reports its exit to; 0 for none.
    parent: Pid,
    /// Process group and session, for job control: Ctrl+C goes to the
    /// terminal's foreground group (src/tty.rs).
    pgid: Pid,
    sid: Pid,
    /// Signal handlers, the blocked mask and pending signals.
    signals: SignalState,
    /// A `fork` child's saved registers, consumed by `fork_trampoline` to
    /// return to ring 3 exactly where the parent made the call.
    fork_frame: Option<[u64; FORK_FRAME_WORDS]>,
    /// What `wait4` reports once this exits (set by `exit_with_status`).
    exit_status: u32,
    /// Its name and command line, for `/proc` (`ps`, `top`).
    identity: Identity,
    /// TSC cycles spent running, counted at each switch away from it.
    cpu_cycles: u64,
    /// When it started, in nanoseconds since boot.
    started_nanos: u64,
    /// Asleep in a blocking wait (`Wait::sleep`): shown as sleeping (S)
    /// rather than running, and its time counts as idle.
    waiting: bool,
    /// Armed for a wait (see `Wait`): set before the thread checks whether
    /// it can go on, cleared by whatever wakes it. A thread that finds this
    /// already cleared when it goes to sleep was woken while checking, and
    /// checks again instead of sleeping.
    armed: bool,
    /// Asleep: off the ready queue until something wakes it.
    blocked: bool,
    /// The address space that was live when it was last switched away
    /// from, to come back to. Usually its own (`page_table`), but a
    /// syscall preempted inside `with_kernel_page_table` must resume under
    /// the kernel's. `None` until it first is switched away from.
    resume_cr3: Option<PhysFrame>,
    /// How often it's been suspended by itself or another of its process
    /// (`suspend`): it runs none of its program until that's 0 again.
    suspended: u32,
    /// What others wait for by a handle until it ends (src/waitable.rs), if
    /// its system has that and somebody asked.
    waitable: Option<Arc<Waitable>>,
    /// Stopped by this signal (SIGTSTP, SIGSTOP, ...) until SIGCONT; 0 when
    /// not stopped (see `stop_current`).
    stopped: u8,
    /// Its parent hasn't yet been told, by `wait4` with WUNTRACED, that it
    /// stopped; or, with WCONTINUED, that it was continued.
    stop_unreported: bool,
    continue_unreported: bool,
    /// What it's waiting for (see `Channel`); the first
    /// `wait_channel_count` entries count.
    wait_channels: [Channel; MAX_WAIT_CHANNELS],
    wait_channel_count: usize,
    /// When to wake it regardless, in nanoseconds since boot; 0 for never.
    wake_at: u64,
    /// For a thread meant to drop into ring 3 via the shared
    /// `ring3_trampoline` (`spawn_user`, below) — the user-mode entry
    /// point, initial stack pointer, and argument block (where it lives in
    /// the new address space, and how many bytes of it are meaningful —
    /// see `elf::LoadedProgram`), consumed once the same way `entry` is. `None`
    /// for every other thread: the fixed handful of boot-time demos in
    /// src/userspace.rs each carry their own dedicated entry/stack-top
    /// statics instead (fine for them — there's only ever one of each in
    /// flight at a time — but that doesn't generalize to spawning
    /// arbitrary programs on demand, where two spawns could race to stomp
    /// the same statics), and the boot thread never runs through any
    /// trampoline at all.
    user_entry: Option<(VirtAddr, VirtAddr, VirtAddr, u64)>,
    /// The process this thread belongs to (Linux's thread group id): the
    /// pid of its first thread, which is what `getpid` returns and what a
    /// parent's `wait4` and `kill` name. The same as the thread's own pid
    /// in a single-threaded process; 0 for a kernel thread.
    ///
    /// A process's threads share its address space, descriptors, directory,
    /// heap and `mmap` bookkeeping, signal handlers, parent, process group,
    /// session and name. Each thread keeps its own copy of those, and
    /// whatever changes one copies it to the others (`sync_group`), so
    /// reading them stays as it was for a single thread.
    tgid: Pid,
    /// Where to write 0, and futex-wake, when this thread exits
    /// (`set_tid_address`, `clone`'s CLONE_CHILD_CLEARTID): how
    /// `pthread_join` learns a thread has finished. 0 for nowhere.
    clear_child_tid: u64,
    /// Told to end by another thread of its process (`exit_group`, a fatal
    /// signal, `execve`): it exits at its next chance, quietly.
    zapped: bool,
    /// It has exited, and is its core's `zombie` until it's freed.
    exited: bool,
    /// What a core runs when there's nothing else: it halts it. (The boot
    /// thread is one of these too, once it's done.) It's never asleep and,
    /// once `idle` runs, never in the ready queue.
    idle: bool,
    /// The cores it may run on: a bit for each, by its number.
    affinity: u64,
    /// Has run `execve` since it was forked (Linux's PF_FORKNOEXEC
    /// cleared): its parent can no longer move it to another process group
    /// (`set_pgid`). Velora's own `spawn` counts as an exec.
    execed: bool,
    /// The signal its parent gets when the process ends: SIGCHLD for
    /// `fork`, whatever `clone` was given otherwise, 0 for none. A child
    /// whose exit signal isn't SIGCHLD is a "clone child", which `wait4`
    /// finds only with __WCLONE or __WALL.
    exit_signal: u8,
    /// The bits a futex wait is for (FUTEX_WAIT_BITSET; all of them for
    /// FUTEX_WAIT): a wake reaches it only if they share one.
    futex_bitset: u32,
    /// Woken by a futex wake (not a signal or the timeout) since its wait
    /// began: the wait then succeeds even if a signal is pending too.
    futex_woken: bool,
    /// Where a new process writes its pid when it first runs, in its own
    /// memory (`clone`'s CLONE_CHILD_SETTID without CLONE_VM). 0 for none.
    set_child_tid: u64,
    /// Made by `vfork` (`clone`'s CLONE_VFORK), and still in its parent's
    /// memory: the parent waits until this is cleared.
    vfork: bool,
}

/// What an open descriptor refers to: see src/file.rs.
use crate::cred::Credentials;
use crate::personality::{self, Personality};
use crate::regions::Regions;
use crate::file::Handle;
use crate::signal::{SigInfo, SignalState};
use crate::waitable::Waitable;

/// One slot of a process's descriptor table.
#[derive(Clone)]
struct FdEntry {
    handle: Handle,
    /// FD_CLOEXEC: closed by `execve`.
    cloexec: bool,
}

/// RLIMIT_NOFILE's defaults, Linux's INR_OPEN_CUR and INR_OPEN_MAX: a
/// process may have descriptors 0 to 1023 open, and may raise that to
/// 4096 (or further, being root, up to `NR_OPEN`).
pub const NOFILE_SOFT: u64 = 1024;
pub const NOFILE_HARD: u64 = 4096;

/// The most a hard RLIMIT_NOFILE can be: Linux's `fs.nr_open` default.
pub const NR_OPEN: u64 = 1 << 20;

/// The smallest descriptor table, Linux's NR_OPEN_DEFAULT.
const TABLE_MIN: usize = 64;

/// A process's descriptor table and its RLIMIT_NOFILE, as Linux's
/// `files_struct` and the limit kept beside it: shared by the process's
/// threads, copied by `fork`. Touched only under SCHEDULER's lock and the
/// kernel's page table; nothing in it is dropped there but by callers
/// that hand the handles back to be closed after.
#[derive(Clone)]
struct Files {
    /// One slot per descriptor. Its length is the table's size, grown as
    /// Linux grows its own (`table_size`): `select` reads no further.
    slots: Vec<Option<FdEntry>>,
    soft: u64,
    hard: u64,
}

type SharedFiles = Arc<spin::Mutex<Files>>;

impl Files {
    fn new() -> Files {
        Files { slots: Vec::new(), soft: NOFILE_SOFT, hard: NOFILE_HARD }
    }

    /// Make room for descriptor `fd`. False if the heap can't.
    fn grow_to(&mut self, fd: usize) -> bool {
        if fd < self.slots.len() {
            return true;
        }
        let size = table_size(fd);
        if self.slots.try_reserve_exact(size - self.slots.len()).is_err() {
            return false;
        }
        self.slots.resize_with(size, || None);
        true
    }

    /// A copy for a `fork` child, sized as Linux's `dup_fd` sizes it: to
    /// the highest descriptor open, not to how big this one grew.
    fn copy(&self) -> Files {
        let highest = self.slots.iter().rposition(Option::is_some).map_or(0, |fd| fd + 1);
        let open = highest.div_ceil(TABLE_MIN) * TABLE_MIN;
        let size = if open <= TABLE_MIN { TABLE_MIN } else { table_size(open - 1) };
        let mut slots = Vec::with_capacity(size);
        slots.extend(self.slots.iter().take(size).cloned());
        slots.resize_with(size, || None);
        Files { slots, soft: self.soft, hard: self.hard }
    }

    /// Every handle, taken out, to be closed by the caller.
    fn take_all(&mut self) -> Vec<Handle> {
        self.slots.iter_mut().filter_map(Option::take).map(|entry| entry.handle).collect()
    }
}

/// How many slots a table holding descriptor `fd` has, as Linux's
/// `alloc_fdtable`: at least 64, then the next power of two of 128-slot
/// blocks.
fn table_size(fd: usize) -> usize {
    if fd < TABLE_MIN {
        return TABLE_MIN;
    }
    (fd / 128 + 1).next_power_of_two() * 128
}

/// The running thread's table, made if it has none yet. Called under the
/// kernel's page table (`with_current_thread`).
fn files_of(thread: &mut Thread) -> &SharedFiles {
    thread.open_files.get_or_insert_with(|| Arc::new(spin::Mutex::new(Files::new())))
}

/// Run `f` on the running process's descriptor table.
fn with_files<R>(f: impl FnOnce(&mut Files) -> R) -> R {
    with_current_thread(|thread| f(&mut files_of(thread).lock()))
}

/// How many registers a fork child's saved frame holds (src/personality/linux/mod.rs's
/// `SyscallFrame`).
pub const FORK_FRAME_WORDS: usize = 16;

/// How much of a command line `/proc/<pid>/cmdline` keeps.
pub const CMDLINE_CAPACITY: usize = 256;

/// A process's name (what Linux calls `comm`: the program file's name, at
/// most 15 bytes) and command line (its arguments, each ending in a NUL).
/// Kept inline, like the rest of `Thread`.
#[derive(Clone, Copy)]
pub struct Identity {
    name: [u8; 16],
    name_len: usize,
    cmdline: [u8; CMDLINE_CAPACITY],
    cmdline_len: usize,
}

impl Identity {
    const EMPTY: Identity = Identity { name: [0; 16], name_len: 0, cmdline: [0; CMDLINE_CAPACITY], cmdline_len: 0 };

    /// The identity of a program started from file `path` with arguments
    /// `argv`.
    pub fn new(path: &[u8], argv: &[&[u8]]) -> Identity {
        let mut identity = Identity::EMPTY;
        identity.set_name(path.rsplit(|&b| b == b'/').next().unwrap_or(path));
        for arg in argv {
            let room = CMDLINE_CAPACITY - identity.cmdline_len;
            if room < 1 {
                break;
            }
            let take = arg.len().min(room - 1);
            identity.cmdline[identity.cmdline_len..identity.cmdline_len + take].copy_from_slice(&arg[..take]);
            identity.cmdline_len += take + 1; // the NUL is already there
        }
        identity
    }

    pub fn set_name(&mut self, name: &[u8]) {
        let len = name.iter().position(|&b| b == 0).unwrap_or(name.len()).min(15);
        self.name = [0; 16];
        self.name[..len].copy_from_slice(&name[..len]);
        self.name_len = len;
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..self.name_len]
    }

    pub fn cmdline(&self) -> &[u8] {
        &self.cmdline[..self.cmdline_len]
    }
}

impl Thread {
    /// A thread with nothing open and nothing set: the fields every kind
    /// of thread starts from.
    fn new(
        stack_pointer: u64,
        stack_base: *mut u8,
        stack_size: usize,
        entry: Option<fn() -> !>,
        page_table: Option<PhysFrame>,
        user_entry: Option<(VirtAddr, VirtAddr, VirtAddr, u64)>,
    ) -> Thread {
        Thread {
            stack_pointer,
            stack_base,
            stack_size,
            entry,
            page_table,
            kernel_stack_top: if stack_base.is_null() { 0 } else { stack_base as u64 + stack_size as u64 },
            fs_base: 0,
            gs_base: 0,
            fpu_state: FpuState::new(),
            personality: &personality::velora::PERSONALITY,
            user_memory: UserMemory::EMPTY,
            mmap_claim: None,
            open_files: None,
            cwd: String::new(),
            exe: String::new(),
            regions: None,
            root: String::new(),
            dumpable: true,
            umask: 0o022,
            credentials: Credentials::ROOT,
            parent: 0,
            pgid: 0,
            sid: 0,
            signals: SignalState::new(),
            fork_frame: None,
            exit_status: 0,
            identity: Identity::EMPTY,
            cpu_cycles: 0,
            started_nanos: crate::time::uptime_nanos(),
            waiting: false,
            armed: false,
            blocked: false,
            resume_cr3: None,
            suspended: 0,
            waitable: None,
            stopped: 0,
            stop_unreported: false,
            continue_unreported: false,
            wait_channels: [0; MAX_WAIT_CHANNELS],
            wait_channel_count: 0,
            wake_at: 0,
            user_entry,
            tgid: 0,
            clear_child_tid: 0,
            zapped: false,
            exited: false,
            idle: false,
            affinity: u64::MAX,
            execed: false,
            exit_signal: crate::signal::SIGCHLD,
            futex_bitset: u32::MAX,
            futex_woken: false,
            set_child_tid: 0,
            vfork: false,
        }
    }
}

/// A process that has exited but whose parent hasn't collected its status
/// with `wait4` yet (what Unix calls a zombie; here only this record is
/// kept, everything else is already freed).
#[derive(Clone, Copy)]
struct ExitRecord {
    pid: Pid,
    parent: Pid,
    pgid: Pid,
    /// Its exit signal wasn't SIGCHLD (see `Thread::exit_signal`).
    clone_child: bool,
    /// In `wait`'s encoding: exit code << 8, or the signal that killed it.
    status: u32,
}

const MAX_EXIT_RECORDS: usize = 2 * MAX_THREADS;

/// The lowest fd `syscall::SYS_OPEN` will ever hand back — 0, 1 and 2 stay
/// permanently reserved for stdin/stdout/stderr, so a real open file's fd
/// never collides with any of them. (2 was handed out as a file until the
/// Linux syscall interface arrived, where fd 2 is always stderr.)
pub const FIRST_FILE_FD: u64 = 3;

/// A fixed-capacity FIFO of thread ids — deliberately not a heap-backed
/// `VecDeque`. `schedule()` runs from inside the timer ISR, which can fire
/// with *any* thread's address space active (interrupts don't switch CR3
/// on their own — see `context::switch_to`'s doc comment), including an
/// isolated one that doesn't map the kernel heap at all. A `VecDeque`'s
/// struct (pointer/len/cap) would still live in this static (so, always
/// reachable), but the actual buffer it points to would not be — so
/// touching it while an isolated address space is active would fault
/// exactly like any other access to unmapped memory. Every element instead
/// lives inline, right here, in the same static as everything else
/// `schedule()` touches.
struct ReadyQueue {
    ids: [ThreadId; MAX_THREADS],
    head: usize,
    len: usize,
}

impl ReadyQueue {
    const fn new() -> Self {
        ReadyQueue {
            ids: [0; MAX_THREADS],
            head: 0,
            len: 0,
        }
    }

    fn push_back(&mut self, id: ThreadId) {
        assert!(self.len < MAX_THREADS, "ready queue full");
        let index = (self.head + self.len) % MAX_THREADS;
        self.ids[index] = id;
        self.len += 1;
    }

    /// Take out the first that `fits`.
    fn take(&mut self, fits: impl Fn(ThreadId) -> bool) -> Option<ThreadId> {
        let place = |i: usize| (self.head + i) % MAX_THREADS;
        let at = (0..self.len).find(|i| fits(self.ids[place(*i)]))?;
        let id = self.ids[place(at)];
        // Those before it move up.
        for i in (0..at).rev() {
            self.ids[(self.head + i + 1) % MAX_THREADS] = self.ids[(self.head + i) % MAX_THREADS];
        }
        self.head = (self.head + 1) % MAX_THREADS;
        self.len -= 1;
        Some(id)
    }
}

// `Thread` holds a raw pointer (`stack_base`), which by default makes it
// !Send. Every access happens through `SCHEDULER`'s spin::Mutex, so it's
// never touched from two places at once.
unsafe impl Send for Thread {}

/// What the scheduler keeps for each core.
#[derive(Clone, Copy)]
struct OnCore {
    /// The thread it's running; `NO_THREAD` for a core that the scheduler
    /// doesn't use.
    current: ThreadId,
    /// Set by `exit_current_thread()` to the thread it just switched away
    /// from for good — its slot in `threads` is still occupied (so its
    /// `stack_base`/`stack_size` are on hand) but it will never run again.
    /// `reap_zombie()` frees it and clears this the next time *any* other
    /// thread reaches a scheduling decision — never here, since a thread
    /// can't free the stack it's still executing on. At most one pending
    /// zombie ever exists on a core: `reap_zombie()` runs at the top of both
    /// `schedule()` and `exit_current_thread()`, so nothing new can be
    /// switched away from until the previous one is cleared.
    zombie: Option<ThreadId>,
    /// The TSC when its thread was switched to, for CPU time.
    switched_in: u64,
    /// The thread it runs when there's no other; `NO_THREAD` for the first
    /// core while Velora starts, when the boot thread takes its turn.
    idle: ThreadId,
    /// TSC cycles spent in user processes, kernel threads, and nothing, since
    /// boot, without the running thread's since `switched_in`.
    totals: [u64; 3],
}

const NO_THREAD: ThreadId = usize::MAX;

/// How many threads there's room for, the cores' idle ones included.
const SLOTS: usize = MAX_THREADS + this_core::MAX;

impl SchedulerState {
    /// The thread this core is running.
    fn current(&self) -> ThreadId {
        self.cores[this_core::number()].current
    }

    fn this_core(&mut self) -> &mut OnCore {
        &mut self.cores[this_core::number()]
    }

    /// Whether the thread in `slot` has exited, on any core, and only waits
    /// to be freed.
    fn is_zombie(&self, slot: ThreadId) -> bool {
        self.threads[slot].as_ref().is_some_and(|thread| thread.exited)
    }

    /// The core that's running the thread in `slot`.
    fn core_of(&self, slot: ThreadId) -> Option<usize> {
        this_core::numbers(this_core::used()).find(|core| self.cores[*core].current == slot)
    }

    /// Whether the thread in `slot` may run on core `core`.
    fn may_run(&self, slot: ThreadId, core: usize) -> bool {
        self.threads[slot].as_ref().is_some_and(|thread| thread.affinity & 1 << core != 0)
    }

    /// Take the next thread for this core out of the ready queue.
    fn take_ready(&mut self) -> Option<ThreadId> {
        let bit = 1u64 << this_core::number();
        let threads = &self.threads;
        self.ready_queue.take(|slot| threads[slot].as_ref().is_some_and(|thread| thread.affinity & bit != 0))
    }

    /// Put the thread in `slot` in the ready queue, and see that a core comes
    /// for it, if one has nothing to do.
    fn make_ready(&mut self, slot: ThreadId) {
        self.ready_queue.push_back(slot);
        self.find_core(slot);
    }

    /// Wake a core that has nothing to do for the thread in `slot`, which is
    /// in the ready queue.
    fn find_core(&mut self, slot: ThreadId) {
        let this = this_core::number();
        let here = &self.cores[this];
        if here.current == here.idle && self.ready_queue.len == 1 && self.may_run(slot, this) {
            return; // this one, once it's done with what interrupted it
        }
        let allowed = self.threads[slot].as_ref().map_or(0, |thread| thread.affinity);
        for core in this_core::numbers(allowed & this_core::used() & !(1 << this)) {
            if this_core::block_of(core).idle.swap(false, Ordering::Relaxed) {
                kernel_lock::call(core);
                return;
            }
        }
    }

    /// If the thread in `slot` is running a program, on another core, have it
    /// come into the kernel, where it sees what has changed for it.
    fn call_thread(&self, slot: ThreadId) {
        if let Some(core) = self.core_of(slot)
            && core != this_core::number()
            && this_core::block_of(core).in_program.load(Ordering::Relaxed)
        {
            kernel_lock::call(core);
        }
    }
}

struct SchedulerState {
    /// The thread table: `MAX_THREADS` slots, and after them one for each
    /// core's idle thread (but the first core's, which is thread 0). Those
    /// have no pid, and nothing that goes by `top` sees them. Not on the
    /// heap, which a process's page table doesn't map: in frames of its own,
    /// reached through the map of all physical memory (as
    /// `memory::SHARES`).
    threads: &'static mut [Option<Thread>],
    /// One past the last slot in use: nothing at or beyond it needs looking
    /// at. (`fill_slot` raises it, `trim_top` lowers it.)
    top: usize,
    ready_queue: ReadyQueue,
    /// What each core is doing, by its number.
    cores: [OnCore; this_core::MAX],
    /// The L4 frame that was active when `init()` ran — i.e. the shared
    /// address space every ordinary (non-isolated) thread runs under.
    /// `schedule()` switches CR3 back to this for any thread whose own
    /// `page_table` is `None`.
    kernel_page_table: PhysFrame,
    /// Bumped every time thread-table slot `i` is (re)populated with a new
    /// thread (`spawn`, `spawn_isolated_inner`, and the boot thread's own
    /// creation in `init`) — see `Pid`'s own doc comment for why: without
    /// this, `thread_alive` polling "is slot N's thread still there" could
    /// be fooled by an unrelated *later* thread that happens to reuse the
    /// same slot after the one actually being waited for already exited —
    /// with a table this small, and threads already cycling through
    /// every slot repeatedly within a single boot (see the reclamation
    /// demos in main.rs), a real possibility, not just a theoretical one.
    slot_generations: [u64; MAX_THREADS],
    /// Exited processes whose parents haven't `wait`ed for them yet.
    exited: [Option<ExitRecord>; MAX_EXIT_RECORDS],
    /// Slots kept free, though empty, for the process (tgid) named: an
    /// `execve` from a thread that isn't its process's first moves that
    /// thread into the first thread's slot, so that its tid becomes the
    /// pid, as on Linux. 0 for a slot nobody holds.
    held: [Pid; MAX_THREADS],
    /// Switches between threads since boot (`/proc/stat`'s `ctxt`).
    switches: u64,
    /// Load averages over 1, 5 and 15 minutes: fixed point, 11 fraction
    /// bits. Updated every 5 seconds.
    loads: [u64; 3],
    /// The TSC at the last load sample.
    load_sampled: u64,
    /// Processes' interval timers (`setitimer`), one entry per process
    /// that has set one.
    itimers: [Itimers; MAX_THREADS],
}

/// A process's interval timers, as Linux keeps them in its signal_struct:
/// ITIMER_REAL counts down in real time and sends SIGALRM; ITIMER_VIRTUAL
/// and ITIMER_PROF are kept and read back but don't count down, since
/// Velora doesn't charge CPU time to processes. All in nanoseconds.
#[derive(Clone, Copy)]
struct Itimers {
    /// Whose (its pid), 0 for an unused entry.
    tgid: Pid,
    /// When ITIMER_REAL fires (uptime), 0 when it's disarmed.
    real_at: u64,
    real_interval: u64,
    /// ITIMER_VIRTUAL's and ITIMER_PROF's (value, interval).
    cpu: [(u64, u64); 2],
}

const NO_ITIMERS: Itimers = Itimers { tgid: 0, real_at: 0, real_interval: 0, cpu: [(0, 0); 2] };

/// An opaque handle to a specific thread, returned by `spawn_isolated`/
/// `spawn_user` and consumed by `thread_alive` (which `syscall::sys_wait`
/// polls). Packs a thread-table slot index together with that slot's
/// generation at the time this pid was issued
/// (`SchedulerState::slot_generations`), so a stale pid can't be confused
/// with an unrelated later thread that happens to reuse the same slot —
/// see `slot_generations`'s own doc comment for why that's a real risk
/// here, not a theoretical one.
pub type Pid = u64;

fn pack_pid(slot: ThreadId, generation: u64) -> Pid {
    (generation << 8) | slot as u64
}

fn unpack_pid(pid: Pid) -> (ThreadId, u64) {
    ((pid & 0xFF) as ThreadId, pid >> 8)
}

static SCHEDULER: Mutex<Option<SchedulerState>> = Mutex::new(None);

/// Register the currently executing context as thread 0 and bring the
/// scheduler up. Must be called once, before `spawn` or `tick`.
pub fn init() {
    let bytes = core::mem::size_of::<Option<Thread>>() * SLOTS;
    let frame = memory::allocate_contiguous(bytes.div_ceil(4096) as u64).expect("no memory for the thread table");
    let table = (memory::physical_memory_offset() + frame.start_address().as_u64()).as_mut_ptr::<Option<Thread>>();
    let threads = unsafe {
        for slot in 0..SLOTS {
            table.add(slot).write(None);
        }
        core::slice::from_raw_parts_mut(table, SLOTS)
    };
    // The boot thread: no stack to allocate, it's already running on one.
    // `stack_pointer` is never read for it until the first time it's
    // switched *away* from, at which point `schedule` fills in a real
    // value. It stays on this core, whose idle thread it becomes: another
    // that took it would leave this one with nothing to run.
    threads[0] = Some(Thread { idle: true, affinity: 1 << this_core::number(), ..Thread::new(0, core::ptr::null_mut(), 0, None, None, None) });
    // Slot 0's own first (and only) generation — every other slot starts
    // at 0, meaning "never yet populated"; `spawn`/`spawn_isolated_inner`
    // bump a slot to its next generation right before creating the thread
    // that goes into it, so those start at 1 the same way.
    let mut slot_generations = [0u64; MAX_THREADS];
    slot_generations[0] = 1;

    let unused = OnCore { current: NO_THREAD, zombie: None, switched_in: 0, idle: NO_THREAD, totals: [0; 3] };
    let mut cores = [unused; this_core::MAX];
    cores[this_core::number()] = OnCore { current: 0, switched_in: unsafe { core::arch::x86_64::_rdtsc() }, ..unused };

    interrupts::without_interrupts(|| {
        let (kernel_page_table, _) = Cr3::read();
        this_core::block().table.store(kernel_page_table.start_address().as_u64(), Ordering::Relaxed);
        *SCHEDULER.lock() = Some(SchedulerState {
            threads,
            top: 1,
            ready_queue: ReadyQueue::new(),
            cores,
            kernel_page_table,
            slot_generations,
            exited: [None; MAX_EXIT_RECORDS],
            held: [0; MAX_THREADS],
            switches: 0,
            loads: [0; 3],
            load_sampled: 0,
            itimers: [NO_ITIMERS; MAX_THREADS],
        });
    });
}

/// The shared kernel address space's L4 frame — the one every ordinary
/// (non-isolated) thread runs under. Interrupt handlers that touch
/// heap-backed state (e.g. the keyboard handler, src/interrupts.rs) need
/// this: such a handler can run with *any* thread's address space active,
/// since interrupts don't care what was interrupted, so it has to force
/// its way back to an address space where the heap is actually mapped
/// before touching anything heap-backed.
pub fn kernel_page_table() -> PhysFrame {
    interrupts::without_interrupts(|| {
        SCHEDULER
            .lock()
            .as_ref()
            .expect("scheduler not initialized")
            .kernel_page_table
    })
}

/// Run `f` with mutable access to the *currently running* thread's own
/// state, having first forced CR3 to the shared kernel address space (and
/// restored whatever was active before, once `f` returns) — the shared
/// precondition every file-descriptor accessor below needs:
/// `Thread::open_files` holds heap-backed `Vec`s, and an isolated caller's
/// own CR3 doesn't map the kernel heap at all (same reasoning as
/// `reap_zombie`'s own CR3 handling, and `syscall::sys_read`'s existing
/// keyboard-queue case this mirrors). SCHEDULER's own lock is taken and
/// released within this call, not held across it.
fn with_current_thread<R>(f: impl FnOnce(&mut Thread) -> R) -> R {
    interrupts::without_interrupts(|| {
        let (caller_page_table, flags) = Cr3::read();
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let needs_switch = caller_page_table != state.kernel_page_table;
        if needs_switch {
            unsafe { Cr3::write(state.kernel_page_table, flags) };
        }

        let thread = state.threads[state.current()]
            .as_mut()
            .expect("current thread missing from thread table");
        let result = f(thread);

        if needs_switch {
            unsafe { Cr3::write(caller_page_table, flags) };
        }
        result
    })
}

/// `with_current_thread` for a change to what a process's threads share:
/// the change is copied to the running thread's siblings afterwards.
fn with_process<R>(f: impl FnOnce(&mut Thread) -> R) -> R {
    interrupts::without_interrupts(|| {
        let (caller_page_table, flags) = Cr3::read();
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let needs_switch = caller_page_table != state.kernel_page_table;
        if needs_switch {
            unsafe { Cr3::write(state.kernel_page_table, flags) };
        }
        let current = state.current();
        let result = f(state.threads[current].as_mut().expect("current thread missing from thread table"));
        sync_group(state, current, true);
        if needs_switch {
            unsafe { Cr3::write(caller_page_table, flags) };
        }
        result
    })
}

/// Whether thread `slot` is another live thread of process `tgid`
/// (exited ones waiting to be freed don't count).
fn is_sibling(state: &SchedulerState, slot: ThreadId, tgid: Pid, except: ThreadId) -> bool {
    tgid != 0
        && slot != except
        && !state.is_zombie(slot)
        && state.threads[slot].as_ref().is_some_and(|t| t.tgid == tgid)
}

/// Copy what a process's threads share from thread `from` to the others.
/// `heap` includes the descriptor table and directory, which live on the
/// heap: only under the kernel's page table. The rest is stored inline,
/// so it can be copied from anywhere, the timer interrupt included.
/// Nothing to do, and cheap, for a single-threaded process.
///
/// Descriptor tables replaced here never hold a description's last
/// reference: anything closed was handed back to the caller first.
fn sync_group(state: &mut SchedulerState, from: ThreadId, heap: bool) {
    let Some(source) = state.threads[from].as_ref() else { return };
    let tgid = source.tgid;
    if !(0..state.top).any(|slot| is_sibling(state, slot, tgid, from)) {
        return;
    }
    let (memory, actions, parent, pgid, sid, identity, umask) =
        (source.user_memory, source.signals.actions, source.parent, source.pgid, source.sid, source.identity, source.umask);
    // The descriptor table is shared already: only the directory is copied.
    let (paths, dumpable) = (heap.then(|| (source.cwd.clone(), source.root.clone(), source.exe.clone())), source.dumpable);
    for slot in 0..state.top {
        if !is_sibling(state, slot, tgid, from) {
            continue;
        }
        let thread = state.threads[slot].as_mut().unwrap();
        thread.user_memory = memory;
        thread.signals.actions = actions;
        thread.parent = parent;
        thread.pgid = pgid;
        thread.sid = sid;
        thread.identity = identity;
        thread.umask = umask;
        thread.dumpable = dumpable;
        if let Some((cwd, root, exe)) = &paths {
            thread.exe = exe.clone();
            thread.cwd = cwd.clone();
            thread.root = root.clone();
        }
    }
}

/// The thread to act on for process `pid`: its first thread if that's
/// still running, otherwise any live thread of it.
fn process_slot(state: &SchedulerState, pid: Pid) -> Option<ThreadId> {
    if let Some(slot) = slot_of(state, pid)
        && !state.is_zombie(slot)
        && state.threads[slot].as_ref().is_some_and(|t| t.tgid == pid || t.tgid == 0)
    {
        return Some(slot);
    }
    (0..state.top).find(|&slot| is_sibling(state, slot, pid, usize::MAX))
}

/// Which thread of process `pid` gets a signal sent to the process: one
/// that doesn't block it, if there is one, else its first thread.
fn signal_target(state: &SchedulerState, pid: Pid, signal: u8) -> Option<ThreadId> {
    let first = process_slot(state, pid)?;
    let tgid = state.threads[first].as_ref()?.tgid;
    let unblocked = |slot: ThreadId| {
        state.threads[slot].as_ref().is_some_and(|t| t.signals.blocked & crate::signal::bit(signal) == 0)
    };
    if unblocked(first) {
        return Some(first);
    }
    Some((0..state.top).find(|&slot| is_sibling(state, slot, tgid, first) && unblocked(slot)).unwrap_or(first))
}

/// The running thread's process id (`getpid`).
pub fn current_tgid() -> Pid {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let thread = state.threads[state.current()].as_ref();
        thread.map(|t| t.tgid).filter(|&t| t != 0).unwrap_or_else(|| pack_pid(state.current(), state.slot_generations[state.current()]))
    })
}

/// Whether the running thread's process has other threads.
pub fn has_sibling_threads() -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let tgid = state.threads[state.current()].as_ref().map_or(0, |t| t.tgid);
        (0..state.top).any(|slot| is_sibling(state, slot, tgid, state.current()))
    })
}

/// Whether another thread of the running process is mapping something at one
/// of the `length` addresses from `start` just now (`claim_mmap`). What's
/// there may be gone for a moment, to be replaced: whoever finds nothing has
/// to wait and look again.
pub fn being_mapped(start: u64, length: u64) -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let Some(state) = guard.as_ref() else { return false };
        let current = state.current();
        let tgid = state.threads[current].as_ref().map_or(0, |t| t.tgid);
        (0..state.top).any(|slot| {
            is_sibling(state, slot, tgid, current)
                && state.threads[slot]
                    .as_ref()
                    .and_then(|t| t.mmap_claim)
                    .is_some_and(|(from, to)| start < to && from < start.saturating_add(length))
        })
    })
}

/// Whether any other thread of the running process still exists, even
/// one that has exited but isn't freed yet (and so still holds the
/// address space). `execve` waits for this to become false.
pub fn sibling_threads_remain() -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let tgid = state.threads[state.current()].as_ref().map_or(0, |t| t.tgid);
        tgid != 0
            && (0..state.top)
                .any(|slot| slot != state.current() && state.threads[slot].as_ref().is_some_and(|t| t.tgid == tgid))
    })
}

/// Tell every other thread of the running process to end (`zapped`),
/// ending any stop so they can. With `status`, it becomes the status the
/// process exits with, whichever thread turns out to be the last.
///
/// Only one thread can do this: one that was zapped itself (by an
/// `exit_group`, a fatal signal or another thread's `execve` that got
/// there first) changes nothing, and returns false. It's on its way out,
/// and whoever zapped it decides how the process ends, as Linux's
/// `do_group_exit` and `de_thread` see a group exit already under way.
///
/// For `execve` (`exec`), the first thread's slot is also held for the
/// caller if it isn't that thread (see `SchedulerState::held`).
pub fn zap_siblings(status: Option<u32>, exec: bool) -> bool {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let tgid = state.threads[current].as_ref().map_or(0, |t| t.tgid);
        if state.threads[current].as_ref().is_some_and(|t| t.zapped) {
            return false;
        }
        if let (Some(status), Some(me)) = (status, state.threads[current].as_mut()) {
            me.exit_status = status;
        }
        // Held only while it's still the first thread's: running, exited,
        // or empty since. (If that thread ended long ago and the slot went
        // to another thread since, the caller keeps its own tid.)
        let (leader, generation) = unpack_pid(tgid);
        let leader_slot_ours = leader < MAX_THREADS
            && leader != current
            && state.slot_generations[leader] == generation
            && state.threads[leader].as_ref().is_none_or(|t| t.tgid == tgid);
        if exec && tgid != 0 && leader_slot_ours {
            state.held[leader] = tgid;
        }
        for slot in 0..state.top {
            if !is_sibling(state, slot, tgid, current) {
                continue;
            }
            let thread = state.threads[slot].as_mut().unwrap();
            thread.zapped = true;
            thread.stopped = 0;
            if let Some(status) = status {
                thread.exit_status = status;
            }
            wake_slot(state, slot);
        }
        true
    })
}

/// Tell one thread to end, `pid`, which isn't the running one. If it's the last
/// of its process by then, the process ends with `status`.
pub fn zap_thread(pid: Pid, status: u32) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let Some(slot) = slot_of(state, pid) else { return };
        if let Some(thread) = state.threads[slot].as_mut()
            && !thread.zapped
        {
            thread.zapped = true;
            thread.exit_status = status;
            wake_slot(state, slot);
        }
    })
}

/// Suspend thread `pid`, or undo that once. How often it was suspended before,
/// or None if there's no such thread any more, or it's been too often. (0 can't
/// be undone, and stays.)
pub fn suspend(pid: Pid, more: bool) -> Option<u32> {
    const MOST: u32 = 127; // Windows' limit
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let slot = slot_of(state, pid).filter(|&slot| !state.is_zombie(slot))?;
        let thread = state.threads[slot].as_mut()?;
        let before = thread.suspended;
        if more && before >= MOST {
            return None;
        }
        thread.suspended = if more { before + 1 } else { before.saturating_sub(1) };
        // To stop, or to go on.
        wake_slot(state, slot);
        Some(before)
    })
}

/// Whether the running thread has to wait until it's resumed.
pub fn current_suspended() -> bool {
    with_running(|thread| thread.suspended > 0 && !thread.zapped)
}

/// What others wait for until the running thread ends, made by `make` from its
/// pid if there isn't one yet. Under the kernel's page table.
pub fn current_waitable(make: fn(Pid) -> Arc<Waitable>) -> Arc<Waitable> {
    if let Some(waitable) = with_running(|thread| thread.waitable.clone()) {
        return waitable;
    }
    let new = make(current_pid());
    with_running(|thread| thread.waitable = Some(new.clone()));
    new
}

/// The same for thread `pid`, if it's of the running process.
pub fn waitable_of(pid: Pid, make: fn(Pid) -> Arc<Waitable>) -> Option<Arc<Waitable>> {
    let new = make(pid);
    let tgid = current_tgid();
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut()?;
        let slot = slot_of(state, pid).filter(|&slot| !state.is_zombie(slot))?;
        let thread = state.threads[slot].as_mut().filter(|thread| thread.tgid == tgid)?;
        Some(thread.waitable.get_or_insert(new).clone())
    })
}

/// The threads of the running process. Under the kernel's page table.
pub fn current_threads() -> Vec<Pid> {
    let tgid = current_tgid();
    let mut found = Vec::with_capacity(MAX_THREADS);
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let Some(state) = guard.as_ref() else { return };
        for slot in 0..state.top {
            if is_sibling(state, slot, tgid, NO_THREAD) {
                found.push(pack_pid(slot, state.slot_generations[slot]));
            }
        }
    });
    found
}

/// Whether another thread has told the running one to end.
pub fn current_zapped() -> bool {
    with_running(|thread| thread.zapped)
}

/// Set where to write 0 and futex-wake when the running thread exits
/// (`set_tid_address`).
pub fn set_clear_child_tid(address: u64) {
    with_running(|thread| thread.clear_child_tid = address);
}

/// Take the running thread's `clear_child_tid` address, for its exit.
pub fn take_clear_child_tid() -> u64 {
    with_running(|thread| core::mem::take(&mut thread.clear_child_tid))
}

/// The pid of the running thread, as `spawn`/`spawn_user` would have
/// returned it.
pub fn current_pid() -> Pid {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        pack_pid(state.current(), state.slot_generations[state.current()])
    })
}

/// Set the running thread's FS base (see `Thread::fs_base`), both in the
/// CPU now and in the thread table, so it survives the next switch.
pub fn set_current_fs_base(base: VirtAddr) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        if let Some(thread) = state.threads[current].as_mut() {
            thread.fs_base = base.as_u64();
        }
        FsBase::write(base);
    })
}

/// The description open at descriptor `fd` of the running process.
pub fn fd_get(fd: u64) -> Option<Handle> {
    with_files(|files| {
        let slot = files.slots.get(usize::try_from(fd).ok()?)?;
        slot.as_ref().map(|entry| entry.handle.clone())
    })
}

/// Run `f` on process `pid`'s descriptors. Needs the kernel's page table.
fn with_files_of<R>(pid: Pid, f: impl FnOnce(&Files) -> R) -> Option<R> {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut()?;
        let slot = process_slot(state, pid)?;
        let files = state.threads[slot].as_ref()?.open_files.as_ref()?;
        Some(f(&files.lock()))
    })
}

/// The descriptors process `pid` has open, for /proc/<pid>/fd.
pub fn descriptors(pid: Pid) -> Vec<u64> {
    with_files_of(pid, |files| (0..).zip(&files.slots).filter(|(_, slot)| slot.is_some()).map(|(fd, _)| fd).collect())
        .unwrap_or_default()
}

/// What process `pid`'s descriptor `fd` was opened as.
pub fn descriptor_name(pid: Pid, fd: u64) -> Option<alloc::string::String> {
    with_files_of(pid, |files| {
        let entry = files.slots.get(usize::try_from(fd).ok()?)?.as_ref()?;
        Some(alloc::string::String::from(entry.handle.name()))
    })?
}

/// Give `handle` the lowest free descriptor at or above `min`, as `open`,
/// `dup` and `F_DUPFD` do: below the soft RLIMIT_NOFILE. `None` if every
/// slot from there up to the limit is taken (TooManyOpen); the handle is
/// dropped, so call this where that's safe, as for any close.
pub fn fd_install(handle: Handle, cloexec: bool, min: u64) -> Option<u64> {
    let mut handle = Some(handle);
    let installed = with_files(|files| {
        let limit = files.soft.min(NR_OPEN) as usize;
        let start = usize::try_from(min).ok()?;
        let free = (start..files.slots.len().min(limit)).find(|&i| files.slots[i].is_none());
        let slot = match free {
            Some(slot) => slot,
            None => {
                // Past the table: grow it, if the limit allows.
                let slot = start.max(files.slots.len());
                if slot >= limit || !files.grow_to(slot) {
                    return None;
                }
                slot
            }
        };
        files.slots[slot] = Some(FdEntry { handle: handle.take()?, cloexec });
        Some(slot as u64)
    });
    // Not installed: closed here, outside the lock.
    with_kernel_page_table(|| drop(handle));
    installed
}

/// Put `handle` at exactly descriptor `fd` (`dup2`), returning whatever was
/// there before so the caller can close it. `Err(NotOpen)` if `fd` is at or
/// past the soft RLIMIT_NOFILE, `Err(TooManyOpen)` if the table can't grow to
/// it (the handle is then closed, outside the lock).
pub fn fd_set(fd: u64, handle: Handle, cloexec: bool) -> Result<Option<Handle>, Error> {
    let result = with_files(|files| {
        let Ok(slot) = usize::try_from(fd) else { return Err((Error::NotOpen, handle)) };
        if fd >= files.soft {
            return Err((Error::NotOpen, handle));
        }
        if !files.grow_to(slot) {
            return Err((Error::TooManyOpen, handle));
        }
        Ok(files.slots[slot].replace(FdEntry { handle, cloexec }).map(|old| old.handle))
    });
    match result {
        Ok(old) => Ok(old),
        Err((errno, handle)) => {
            with_kernel_page_table(|| drop(handle));
            Err(errno)
        }
    }
}

/// Free descriptor `fd`, handing back its description.
pub fn fd_take(fd: u64) -> Option<Handle> {
    with_files(|files| {
        let slot = files.slots.get_mut(usize::try_from(fd).ok()?)?;
        slot.take().map(|entry| entry.handle)
    })
}

/// Free every descriptor of the running process (all its threads),
/// handing back their descriptions.
pub fn fd_take_all() -> Vec<Handle> {
    with_files(Files::take_all)
}

/// Let go of the running thread's hold on its process's table, for a
/// thread exiting while others may go on: the descriptors close (handed
/// back here) only if it was the last thread holding the table.
pub fn fd_take_own() -> Vec<Handle> {
    with_current_thread(|thread| match thread.open_files.take().map(Arc::try_unwrap) {
        Some(Ok(files)) => files.into_inner().take_all(),
        // Another thread still has it: only a count goes down.
        _ => Vec::new(),
    })
}

/// Free every descriptor marked close-on-exec (for `execve`).
pub fn fd_take_cloexec() -> Vec<Handle> {
    with_files(|files| {
        files
            .slots
            .iter_mut()
            .filter(|slot| slot.as_ref().is_some_and(|entry| entry.cloexec))
            .filter_map(Option::take)
            .map(|entry| entry.handle)
            .collect()
    })
}

/// FD_CLOEXEC for descriptor `fd`: `Some(flag)`, or `None` if it isn't open.
pub fn fd_cloexec(fd: u64) -> Option<bool> {
    with_files(|files| files.slots.get(usize::try_from(fd).ok()?)?.as_ref().map(|entry| entry.cloexec))
}

/// Set FD_CLOEXEC on descriptor `fd`. False if it isn't open.
pub fn fd_set_cloexec(fd: u64, cloexec: bool) -> bool {
    with_files(|files| match usize::try_from(fd).ok().and_then(|fd| files.slots.get_mut(fd)).and_then(Option::as_mut) {
        Some(entry) => {
            entry.cloexec = cloexec;
            true
        }
        None => false,
    })
}

/// How many slots the running process's descriptor table has: `select`
/// looks no further, as Linux's looks no further than its `max_fds`.
pub fn fd_table_size() -> usize {
    with_files(|files| files.slots.len().max(TABLE_MIN))
}

/// The running process's soft RLIMIT_NOFILE.
pub fn nofile_limit() -> u64 {
    with_files(|files| files.soft)
}

/// RLIMIT_NOFILE of process (or thread) `pid`, 0 for the caller: its
/// (soft, hard) limits, then set to `new` if given (already checked).
/// NoSuchProcess if there's no such process.
pub fn nofile(pid: Pid, new: Option<(u64, u64)>) -> Result<(u64, u64), Error> {
    if pid == 0 {
        return Ok(with_files(|files| {
            let old = (files.soft, files.hard);
            if let Some((soft, hard)) = new {
                (files.soft, files.hard) = (soft, hard);
            }
            old
        }));
    }
    interrupts::without_interrupts(|| {
        let (caller_page_table, flags) = Cr3::read();
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let needs_switch = caller_page_table != state.kernel_page_table;
        if needs_switch {
            unsafe { Cr3::write(state.kernel_page_table, flags) };
        }
        let result = (|| {
            let (slot, generation) = unpack_pid(pid);
            let slot = if slot < MAX_THREADS
                && state.slot_generations[slot] == generation
                && state.threads[slot].is_some()
            {
                slot
            } else {
                process_slot(state, pid).ok_or(Error::NoSuchProcess)?
            };
            let thread = state.threads[slot].as_mut().ok_or(Error::NoSuchProcess)?;
            let mut files = files_of(thread).lock();
            let old = (files.soft, files.hard);
            if let Some((soft, hard)) = new {
                (files.soft, files.hard) = (soft, hard);
            }
            Ok(old)
        })();
        if needs_switch {
            unsafe { Cr3::write(caller_page_table, flags) };
        }
        result
    })
}

/// Whether `pid` names a thread or process that exists, a zombie not yet
/// reaped included (as Linux finds them by pid).
pub fn pid_exists(pid: Pid) -> bool {
    thread_alive(pid) || zombie_exists(pid, false) || zombie_exists(pid, true)
}

/// The running thread's current directory, as an absolute path.
pub fn current_cwd() -> String {
    with_current_thread(|thread| if thread.cwd.is_empty() { String::from("/") } else { thread.cwd.clone() })
}

/// Change the running thread's current directory to absolute path `path`.
pub fn set_current_cwd(path: String) {
    with_process(|thread| thread.cwd = path);
}

/// Where the running process's paths start, as a path from the real root:
/// empty unless it used `chroot`.
pub fn current_root() -> String {
    with_current_thread(|thread| thread.root.clone())
}

/// `chroot`, to `path` from the real root ("/" for that itself).
pub fn set_current_root(path: String) {
    with_process(|thread| thread.root = if path == "/" { String::new() } else { path });
}

/// The running thread's personality is also in its core's block, set at each
/// switch: every system call asks for it, and locking the scheduler for that
/// made them 12% slower.
fn set_running_personality(personality: &'static Personality) {
    this_core::block().personality.store(personality as *const Personality as *mut Personality, Ordering::Relaxed);
}

/// Which system the running program is for.
pub fn current_personality() -> &'static Personality {
    // Not to be moved to another core between finding this one's and looking.
    let personality = interrupts::without_interrupts(|| this_core::block().personality.load(Ordering::Relaxed));
    // SAFETY: only ever set from a `&'static`, and never written through.
    unsafe { &*personality }
}

/// PR_GET_DUMPABLE.
pub fn dumpable() -> bool {
    with_current_thread(|thread| thread.dumpable)
}

/// PR_SET_DUMPABLE; and `execve` turns it back on.
pub fn set_dumpable(dumpable: bool) {
    with_process(|thread| thread.dumpable = dumpable);
}

/// `dumpable` for process `pid`.
pub fn dumpable_of(pid: Pid) -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let Some(state) = guard.as_ref() else { return false };
        process_slot(state, pid).and_then(|slot| state.threads[slot].as_ref()).is_some_and(|thread| thread.dumpable)
    })
}

/// `close_range`: free descriptors `first` to `last`, handing them back,
/// or with `cloexec` only have `execve` close them.
pub fn fd_take_range(first: u64, last: u64, cloexec: bool) -> Vec<Handle> {
    with_files(|files| {
        let mut taken = Vec::new();
        for (_, slot) in (0..).zip(&mut files.slots).filter(|(fd, _)| (first..=last).contains(fd)) {
            match slot {
                Some(entry) if cloexec => entry.cloexec = true,
                slot => taken.extend(slot.take().map(|entry| entry.handle)),
            }
        }
        taken
    })
}

/// The running process's umask: the permissions files it makes don't get.
pub fn current_umask() -> u16 {
    with_current_thread(|thread| thread.umask)
}

/// Who the running thread acts as.
pub fn current_credentials() -> Credentials {
    with_running(|thread| thread.credentials)
}

pub fn set_current_credentials(credentials: Credentials) {
    with_running(|thread| thread.credentials = credentials);
}

/// Process `pid`'s credentials (its first thread's), 0 for the caller's
/// own. `None` if there's no such process.
pub fn credentials_of(pid: Pid) -> Option<Credentials> {
    if pid == 0 {
        return Some(current_credentials());
    }
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref()?;
        let slot = slot_of(state, pid).or_else(|| process_slot(state, pid))?;
        state.threads[slot].as_ref().map(|thread| thread.credentials)
    })
}

/// Change the running process's umask. Returns the old one.
pub fn set_current_umask(umask: u16) -> u16 {
    with_process(|thread| core::mem::replace(&mut thread.umask, umask))
}

/// Run `f` with the kernel's own page table active, then switch back to
/// whatever was active before. Anything that touches the kernel heap (file
/// contents, the filesystem) needs this when called from a syscall, since a
/// process's own page table doesn't map the heap.
pub fn with_kernel_page_table<T>(f: impl FnOnce() -> T) -> T {
    let (caller, flags) = Cr3::read();
    let kernel = kernel_page_table();
    if caller != kernel {
        unsafe { Cr3::write(kernel, flags) };
    }
    let result = f();
    if caller != kernel {
        unsafe { Cr3::write(caller, flags) };
    }
    result
}

/// Velora's own `open`: `data` becomes a new read-only open file, at
/// descriptor 3 or above (Velora's own programs use 0-2 as the console
/// whatever the table holds there).
pub fn open_file(data: Vec<u8>) -> Option<u64> {
    with_kernel_page_table(|| fd_install(crate::file::read_only(data), false, FIRST_FILE_FD))
}

/// Velora's own `read` on an open file. `None` for a bad descriptor.
pub fn read_open_file(fd: u64, buf: &mut [u8]) -> Option<usize> {
    if fd < FIRST_FILE_FD {
        return None;
    }
    with_kernel_page_table(|| crate::file::read(fd, buf).ok())
}

/// Velora's own `close`. False for a bad descriptor. The file's buffer is
/// freed here, which needs the kernel's page table.
pub fn close_file(fd: u64) -> bool {
    with_kernel_page_table(|| crate::file::close(fd).is_ok())
}

/// Spawn a new kernel thread running `entry` (which must never return —
/// there's no thread-exit support yet, see the module docs on `Thread`).
/// It joins the round-robin rotation immediately.
pub fn spawn(entry: fn() -> !) {
    spawn_with_stack(entry, STACK_SIZE);
}

/// The same, for one that nests deeper than others: with a stack of `size`
/// bytes, whole pages.
pub fn spawn_with_stack(entry: fn() -> !, size: usize) {
    // Disabled for the whole call, not just the SCHEDULER lock: this also
    // allocates the thread's stack, and holding the global allocator's own
    // lock with interrupts enabled would risk the timer ISR's scheduling
    // code trying to lock it too (see the ready_queue capacity note in
    // `init`).
    interrupts::without_interrupts(|| {
        let layout = Layout::from_size_align(size, 4096).unwrap();
        let stack_base = unsafe { alloc::alloc::alloc(layout) };
        assert!(!stack_base.is_null(), "kernel thread stack allocation failed");
        let stack_pointer = unsafe { build_initial_stack(stack_base, size) };

        let mut guard = SCHEDULER.lock();
        let state = guard
            .as_mut()
            .expect("scheduler::init must be called before spawn");

        let id = free_slot(state).expect("thread table full (MAX_THREADS exceeded)");
        state.slot_generations[id] += 1;

        fill_slot(state, id, Thread::new(stack_pointer, stack_base, size, Some(entry), None, None));
        state.make_ready(id);
    });
}

/// Like `spawn`, but the new thread gets its own address space
/// (`page_table`, an L4 frame built by `memory::new_address_space`)
/// instead of the shared kernel one — `schedule()` switches CR3 to it
/// whenever this thread runs. See src/userspace.rs for the actual ring-3
/// program that runs inside one.
///
/// `kernel_mapper` is the caller's own (shared, currently active) mapper;
/// `isolated_mapper` is the one `memory::new_address_space` handed back
/// alongside `page_table`, for mapping pages into the new space before
/// anything runs under it.
///
/// Returns the new thread's `Pid` — mostly useful via `spawn_user` below,
/// but returned here too for the same reason; nothing stops a caller from
/// ignoring it, as every existing call site (the boot-time demos in
/// src/userspace.rs, none of which need to wait on themselves) does.
pub fn spawn_isolated(
    entry: fn() -> !,
    page_table: PhysFrame,
    kernel_mapper: &mut OffsetPageTable,
    isolated_mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Pid {
    spawn_isolated_inner(entry, None, page_table, &personality::velora::PERSONALITY, kernel_mapper, isolated_mapper, frame_allocator)
        .expect("thread table full (MAX_THREADS exceeded)")
}

/// Like `spawn_isolated`, but for a thread meant to run a *dynamically*
/// loaded ring-3 program (`syscall::sys_spawn`) rather than one of the
/// fixed handful of boot-time demos in src/userspace.rs. Those demos each
/// get away with their own dedicated pair of global statics
/// (`userspace::ELF_DEMO_ENTRY`/`ELF_DEMO_STACK_TOP`) plus a matching
/// one-off trampoline function, because there's only ever one of each in
/// flight at a time — that doesn't generalize to spawning arbitrary
/// programs on demand, where two spawns could race to stomp the same
/// statics. `ring3_trampoline` (below) reads `user_entry`/`user_stack_top`
/// back out of *this thread's own* `Thread` entry instead, so any number
/// of these can be in flight at once.
pub fn spawn_user(
    user_entry: VirtAddr,
    user_stack_top: VirtAddr,
    args_ptr: VirtAddr,
    args_len: u64,
    page_table: PhysFrame,
    personality: &'static Personality,
    kernel_mapper: &mut OffsetPageTable,
    isolated_mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<Pid> {
    spawn_isolated_inner(
        ring3_trampoline,
        Some((user_entry, user_stack_top, args_ptr, args_len)),
        page_table,
        personality,
        kernel_mapper,
        isolated_mapper,
        frame_allocator,
    )
}

/// The shared body of `spawn_isolated` and `spawn_user` — identical in
/// every way except which trampoline the new thread starts at, and
/// whether it carries a `user_entry` for that trampoline to consume.
fn spawn_isolated_inner(
    entry: fn() -> !,
    user_entry: Option<(VirtAddr, VirtAddr, VirtAddr, u64)>,
    page_table: PhysFrame,
    personality: &'static Personality,
    kernel_mapper: &mut OffsetPageTable,
    isolated_mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<Pid> {
    interrupts::without_interrupts(|| {
        // Refuse up front if the table is full, before allocating anything.
        if free_slot(SCHEDULER.lock().as_ref()?).is_none() {
            return None;
        }
        let layout = Layout::from_size_align(STACK_SIZE, 4096).unwrap();
        let stack_base = unsafe { alloc::alloc::alloc(layout) };
        if stack_base.is_null() {
            return None;
        }
        let stack_pointer = unsafe { build_initial_stack(stack_base, STACK_SIZE) };

        // This thread's kernel-mode stack lives in the shared kernel heap,
        // which the isolated address space otherwise can't see at all —
        // that's the whole point of it being isolated. But its own
        // ring-0-side code (thread_trampoline, and whatever setup it does
        // before dropping to ring 3) still needs it, and so does resuming
        // correctly if a timer interrupt preempts it before it gets that
        // far (see the CR3 handling in `schedule()` below). So the exact
        // same physical frames get mapped at the exact same virtual
        // addresses in the isolated table too — kernel-only, not
        // USER_ACCESSIBLE, so ring-3 code running in this same address
        // space still can't reach it, only ring-0 code under this CR3 can.
        let stack_start = VirtAddr::from_ptr(stack_base);
        let first_page = Page::<Size4KiB>::containing_address(stack_start);
        let page_count = STACK_SIZE / 4096;
        for i in 0..page_count as u64 {
            let page = first_page + i;
            let frame = kernel_mapper
                .translate_page(page)
                .expect("thread stack page vanished right after being allocated");
            unsafe {
                isolated_mapper
                    .map_to(
                        page,
                        frame,
                        PageTableFlags::PRESENT | PageTableFlags::WRITABLE,
                        frame_allocator,
                    )
                    .expect("failed to share a thread stack page into its isolated address space")
                    .flush();
            }
        }

        let mut guard = SCHEDULER.lock();
        let state = guard
            .as_mut()
            .expect("scheduler::init must be called before spawn_isolated");

        let id = free_slot(state).expect("thread table full (MAX_THREADS exceeded)");
        state.slot_generations[id] += 1;
        let generation = state.slot_generations[id];

        let mut thread = Thread::new(stack_pointer, stack_base, STACK_SIZE, Some(entry), Some(page_table), user_entry);
        thread.personality = personality;
        if user_entry.is_some() || entry as *const () == fork_trampoline as *const () {
            // A user process: descriptors 0, 1 and 2 are the console. (A
            // fork child's are replaced with copies of its parent's.)
            let mut files = Files::new();
            files.grow_to(0);
            for fd in 0..3 {
                files.slots[fd] = Some(FdEntry { handle: crate::file::console(), cloexec: false });
            }
            thread.open_files = Some(Arc::new(spin::Mutex::new(files)));
        }
        let pid = pack_pid(id, generation);
        thread.pgid = pid;
        thread.sid = pid;
        thread.tgid = pid;
        if thread.page_table.is_some() {
            // A process started by Velora's `spawn` is the child of init,
            // until whoever asked for it says otherwise
            // (`set_spawned_parent`); a fork child's parent is set by
            // `fork_current`. Its program counts as exec'd.
            thread.parent = INIT_PID;
            thread.execed = true;
        }
        fill_slot(state, id, thread);
        state.make_ready(id);

        Some(pid)
    })
}

/// Put a thread in slot `id`.
fn fill_slot(state: &mut SchedulerState, id: ThreadId, thread: Thread) {
    state.threads[id] = Some(thread);
    state.top = state.top.max(id + 1);
}

/// After emptying a slot: lower `SchedulerState::top` to what's in use.
fn trim_top(state: &mut SchedulerState) {
    while state.top > 0 && state.threads[state.top - 1].is_none() {
        state.top -= 1;
    }
}

/// The first slot of the thread table that's empty and not held for an
/// `execve` (`SchedulerState::held`).
fn free_slot(state: &SchedulerState) -> Option<ThreadId> {
    (0..MAX_THREADS).find(|&slot| state.threads[slot].is_none() && state.held[slot] == 0)
}

/// Init's pid, the parent of an orphan and of what Velora's own `spawn`
/// starts. Init is a kernel thread (src/power.rs), not a process in the
/// table, so no slot ever has this pid (every slot's generation starts
/// at 1). Its children's exits are collected at once.
pub const INIT_PID: Pid = 1;

/// Lay down a fake "already switched away" frame at the top of a fresh
/// stack, so `context::switch_to`'s restore sequence lands in
/// `thread_trampoline` exactly as if resuming a real suspended thread. See
/// `context::switch_to`'s doc comment for the frame layout this mirrors.
///
/// # Safety
/// `stack_base` must point to a live allocation of at least `size`
/// bytes, 16-byte aligned.
unsafe fn build_initial_stack(stack_base: *mut u8, size: usize) -> u64 {
    let stack_end = unsafe { stack_base.add(size) } as u64;

    // SysV requires RSP == 8 (mod 16) when a function is entered via
    // `call` (a 16-aligned RSP, minus the 8 bytes `call` just pushed). We
    // fake that: `frame_top` — where the fake return address lives — sits
    // 16 bytes below the (16-aligned) end of the stack, leaving one 8-byte
    // padding slot above it. `ret` pops that return address and leaves RSP
    // at `frame_top + 8`, i.e. `stack_end - 8`, which is `8 (mod 16)` as
    // required — so `thread_trampoline` sees a correctly aligned stack.
    let frame_top = stack_end - 16;

    // High address to low address, matching the order switch_to's restore
    // sequence consumes them: return address (what `ret` jumps to) first,
    // then the six callee-saved GPRs, ending at r15 — whose address
    // becomes the saved stack pointer. (No RFLAGS slot: switch_to doesn't
    // save/restore it — see its doc comment — so there's nothing to fake
    // here either.)
    let frame: [u64; 7] = [
        thread_trampoline as *const () as u64, // "return address"
        0,                                  // rbp
        0,                                  // rbx
        0,                                  // r12
        0,                                  // r13
        0,                                  // r14
        0,                                  // r15
    ];
    let dst = frame_top as *mut u64;
    for (i, &word) in frame.iter().enumerate() {
        unsafe { dst.sub(i).write(word) };
    }

    frame_top - (frame.len() as u64 - 1) * 8 // address of the r15 slot
}

/// Where every freshly spawned thread starts executing. Reached via
/// `context::switch_to`'s `ret`, not a normal call — so it can't take
/// arguments; it looks up its own entry point in the scheduler state
/// instead.
extern "C" fn thread_trampoline() -> ! {
    let entry = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        state.threads[state.current()]
            .as_mut()
            .and_then(|t| t.entry.take())
            .expect("thread_trampoline entered for a thread with no entry point")
    });

    // A brand-new thread lands here with interrupts still disabled:
    // `schedule()` always disables them before a switch, and normally
    // re-enables them itself once the switched-away thread resumes inside
    // `schedule()` again later — but a thread that has never run before
    // doesn't resume inside `schedule()` at all, it starts right here, so
    // nothing has turned them back on yet. Do that now, before running
    // real thread code.
    interrupts::enable();
    entry();
}

/// Where a thread spawned via `spawn_user` starts — stored as its `entry`
/// the same way any other thread's real entry point is, so it's
/// `thread_trampoline`'s own call to `entry()` that reaches this, not a
/// raw `ret`; a plain fn (not `extern "C"`, unlike `thread_trampoline`
/// itself) for exactly that reason. Consumes this thread's own
/// `user_entry` (set once, by `spawn_user`) and drops straight to ring 3
/// there; never returns.
fn ring3_trampoline() -> ! {
    let (entry, stack_top, args_ptr, args_len) = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        state.threads[state.current()]
            .as_mut()
            .and_then(|t| t.user_entry.take())
            .expect("ring3_trampoline entered for a thread with no user entry point")
    });

    // No interrupts::enable() needed here, unlike thread_trampoline: this
    // is reached *through* thread_trampoline's own call to entry(), so
    // interrupts are already enabled by the time execution gets here.
    unsafe { crate::userspace::enter_ring3(entry, stack_top, args_ptr, args_len) }
}

/// Whether `pid` (from `spawn_isolated`/`spawn_user`) still refers to a
/// thread that hasn't finished yet. Checks the slot's *generation* against
/// the one packed into `pid`, not just whether the slot is occupied — see
/// `Pid`'s own doc comment for why. A thread that has exited but whose
/// slot hasn't been reaped yet (the pending zombie) counts as finished:
/// its exit is what wakes `wait_for_exit`, which has to see it gone.
pub fn thread_alive(pid: Pid) -> bool {
    let (slot, generation) = unpack_pid(pid);
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        slot < MAX_THREADS
            && state.threads[slot].is_some()
            && state.slot_generations[slot] == generation
            && !state.is_zombie(slot)
    })
}

/// Block until thread `pid` has exited (returns at once if it already
/// has). For kernel code and Velora's own `wait`, which wait on any
/// thread, not only a child.
pub fn wait_for_exit(pid: Pid) {
    let wait = Wait::new(&[exit_channel(pid)], None);
    while thread_alive(pid) {
        wait.sleep();
    }
}

/// Called from the timer interrupt handler, on the first core: what's done
/// once for them all, and then its own turn.
pub fn tick() {
    sample_load();
    wake_expired();
    take_turns();
}

/// Called from each core's timer interrupt handler. Rotates to the next ready
/// thread, if there is one to switch to.
pub fn take_turns() {
    schedule(Switch::Preempt);
}

/// Have the running thread go on elsewhere if it mayn't be on this core any
/// more (`set_affinity`).
pub fn leave_if_unwanted() {
    let unwanted = interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        guard.as_ref().is_some_and(|state| !state.may_run(state.current(), this_core::number()))
    });
    if unwanted {
        schedule(Switch::Preempt);
    }
}

/// The cores that thread `pid` may run on (0: the running one), of those that
/// there are.
pub fn affinity_of(pid: Pid) -> Option<u64> {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref()?;
        let slot = if pid == 0 { state.current() } else { slot_of(state, pid)? };
        state.threads[slot].as_ref().map(|thread| thread.affinity & this_core::used())
    })
}

/// Let thread `pid` (0: the running one) run only on `cores`, one of which
/// there must be. False if there's no such thread.
pub fn set_affinity(pid: Pid, cores: u64) -> bool {
    let found = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return false };
        let slot = if pid == 0 { Some(state.current()) } else { slot_of(state, pid) };
        let Some(slot) = slot else { return false };
        let Some(thread) = state.threads[slot].as_mut() else { return false };
        thread.affinity = cores;
        let waits = !thread.blocked;
        match state.core_of(slot) {
            Some(core) if !state.may_run(slot, core) => state.call_thread(slot),
            None if waits => state.find_core(slot),
            _ => {}
        }
        true
    });
    leave_if_unwanted();
    found
}

/// Give core `number` a thread to run when there's no other: the code it's
/// running now, on the stack at `stack`. From here on it may take the
/// kernel's lock and call `idle`.
pub fn add_core(number: usize, stack: &'static mut [u128]) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let slot = MAX_THREADS + number;
        let thread = Thread::new(0, stack.as_mut_ptr().cast(), size_of_val(stack), None, None, None);
        state.threads[slot] = Some(Thread { idle: true, affinity: 1 << number, ..thread });
        let core = &mut state.cores[number];
        (core.current, core.idle) = (slot, slot);
        core.switched_in = unsafe { core::arch::x86_64::_rdtsc() };
        let table = state.kernel_page_table.start_address().as_u64();
        this_core::block_of(number).table.store(table, Ordering::Relaxed);
        this_core::use_core(number);
    });
}

/// What each core comes to in the end: run whatever is ready, and halt while
/// nothing is.
pub fn idle() -> ! {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        state.this_core().idle = state.current();
    });
    loop {
        // Comes back once there's nothing for this core, having freed what
        // the last thread left.
        schedule(Switch::Yield);
        interrupts::disable();
        let core = this_core::block();
        let nothing = {
            let guard = SCHEDULER.lock();
            let state = guard.as_ref().expect("scheduler not initialized");
            let queue = &state.ready_queue;
            !(0..queue.len).any(|i| state.may_run(queue.ids[(queue.head + i) % MAX_THREADS], this_core::number()))
        };
        if nothing {
            // Said while this core has the lock: whoever makes something
            // ready after this sees it, and calls.
            core.idle.store(true, Ordering::Relaxed);
            kernel_lock::release(false);
            while core.idle.load(Ordering::Relaxed) {
                // In one step, so that nothing comes between unnoticed.
                interrupts::enable_and_hlt();
                interrupts::disable();
            }
            kernel_lock::acquire();
        }
        interrupts::enable();
    }
}

/// Every 5 seconds, fold the number of processes that want the CPU into
/// the load averages: an exponentially decaying average, as Unix systems
/// have always computed it, with weights e^(-5/60), e^(-5/300) and
/// e^(-5/900) in 11-bit fixed point.
fn sample_load() {
    const FIXED_1: u64 = 1 << 11;
    const DECAY: [u64; 3] = [1884, 2014, 2037];
    let hz = crate::time::tsc_hz();
    if hz == 0 {
        return;
    }
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return };
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        if now.wrapping_sub(state.load_sampled) < 5 * hz {
            return;
        }
        state.load_sampled = now;
        let wanting = state
            .threads
            .iter()
            .enumerate()
            .filter(|(slot, t)| !state.is_zombie(*slot) && t.as_ref().is_some_and(|t| !t.waiting && !t.idle))
            .count() as u64;
        for (load, decay) in state.loads.iter_mut().zip(DECAY) {
            *load = (*load * decay + wanting * FIXED_1 * (FIXED_1 - decay)) >> 11;
        }
    });
}

/// Voluntarily give up the rest of this thread's turn. Unlike `tick()`,
/// this can be called from ordinary (non-interrupt) code.
pub fn yield_now() {
    // What it's waiting for may be up to a thread on another core.
    kernel_lock::let_others();
    schedule(Switch::Yield);
}

/// Whether the running thread can sleep: the boot thread never does (see
/// `schedule`), so it has to keep looking instead.
pub fn may_sleep() -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        guard.as_ref().is_some_and(|state| state.threads[state.current()].as_ref().is_some_and(|thread| !thread.idle))
    })
}

/// Why `schedule()` was called.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Switch {
    /// The timer interrupt: the running thread stays runnable, even if
    /// it's armed for a wait (see `Wait`).
    Preempt,
    /// `yield_now`: likewise.
    Yield,
    /// `Wait::sleep`: leave the ready queue until woken, unless already
    /// woken while checking.
    Block,
}

// ------------------------------------------------------------------
// Waiting: sleep until woken, instead of polling.
// ------------------------------------------------------------------

/// Something a thread can wait for, as in Unix's sleep/wakeup: an opaque
/// key that the thing being waited on and its waiters agree on. A pipe is
/// its buffer's address; the others are built by the functions below.
/// Wakeups can be spurious (two things sharing a key, a signal that turns
/// out to be ignored), so a woken thread always checks again.
pub type Channel = u64;

/// How many channels one wait can watch. `poll` on more distinct things
/// than this checks again every `FALLBACK_POLL_NANOS` instead.
pub const MAX_WAIT_CHANNELS: usize = 8;

/// How often a wait with too many channels to watch checks again.
const FALLBACK_POLL_NANOS: u64 = 10_000_000;

const CHANNEL_TTY: Channel = 0x7717 << 48;
const CHANNEL_EXIT: Channel = 0xE1 << 56;
const CHANNEL_CHILD_EXIT: Channel = 0xC1 << 56;

/// Keyboard input arriving on the terminal.
pub fn tty_channel() -> Channel {
    CHANNEL_TTY
}

/// Thread `pid` exiting.
pub fn exit_channel(pid: Pid) -> Channel {
    CHANNEL_EXIT | pid
}

/// Any child of process `parent` exiting, stopping or being continued
/// (`wait4`).
pub fn child_change_channel(parent: Pid) -> Channel {
    CHANNEL_CHILD_EXIT | parent
}

/// A wait in progress, for the running thread. The pattern, which no
/// wakeup can slip through:
///
/// ```ignore
/// let wait = Wait::new(&[channel], deadline);
/// loop {
///     if let Some(done) = try_it() { return done; } // dropping `wait` ends it
///     if process::interrupted() { return -Interrupted; }
///     wait.sleep();
/// }
/// ```
///
/// The wait is armed before the first check and again after each wakeup,
/// so a wakeup that lands while the thread is checking (from an interrupt,
/// or from another thread it was preempted for) disarms it, and `sleep`
/// then returns at once instead of sleeping through it. Being preempted
/// while armed doesn't put the thread to sleep: it may hold a lock its
/// waker needs. Signals sent to the thread always wake it.
///
/// Waits can nest (a blocking syscall's signal check can stop the process,
/// which waits for SIGCONT): the inner one puts the outer one's channels
/// back when it ends, marked woken, so the outer one checks again rather
/// than sleeping through something that happened meanwhile.
pub struct Wait {
    /// Too many channels to watch: wake up every `FALLBACK_POLL_NANOS`.
    fallback: bool,
    deadline: Option<u64>,
    /// The wait this one is nested in, if any, to restore.
    outer_channels: [Channel; MAX_WAIT_CHANNELS],
    outer_channel_count: usize,
    outer_wake_at: u64,
    /// Not `Send`: it belongs to the running thread.
    _thread: core::marker::PhantomData<*const ()>,
}

impl Wait {
    /// Arm a wait on `channels` (anything waking one of them wakes this
    /// thread), and until `deadline` (nanoseconds since boot) if given.
    pub fn new(channels: &[Channel], deadline: Option<u64>) -> Wait {
        let mut wait = Wait {
            fallback: channels.len() > MAX_WAIT_CHANNELS,
            deadline,
            outer_channels: [0; MAX_WAIT_CHANNELS],
            outer_channel_count: 0,
            outer_wake_at: 0,
            _thread: core::marker::PhantomData,
        };
        with_running(|thread| {
            wait.outer_channels = thread.wait_channels;
            wait.outer_channel_count = thread.wait_channel_count;
            wait.outer_wake_at = thread.wake_at;
            if wait.fallback {
                thread.wait_channel_count = 0;
            } else {
                thread.wait_channels[..channels.len()].copy_from_slice(channels);
                thread.wait_channel_count = channels.len();
            }
        });
        wait.arm();
        wait
    }

    /// Wake up at `deadline` instead of the one given before, for the next
    /// `sleep` only: this is for when what's waited for has a time
    /// of its own. A wakeup that came since the wait was armed still counts.
    pub fn until(&self, deadline: Option<u64>) {
        let wake_at = self.wake_at(deadline);
        with_running(|thread| thread.wake_at = wake_at);
    }

    /// `deadline` as a thread keeps it.
    fn wake_at(&self, deadline: Option<u64>) -> u64 {
        // (0 is never.)
        let mut wake_at = deadline.map_or(0, |deadline| deadline.max(1));
        if self.fallback {
            let soon = crate::time::uptime_nanos() + FALLBACK_POLL_NANOS;
            wake_at = if wake_at == 0 { soon } else { wake_at.min(soon) };
        }
        wake_at
    }

    fn arm(&self) {
        let wake_at = self.wake_at(self.deadline);
        with_running(|thread| {
            thread.wake_at = wake_at;
            thread.armed = true;
        });
    }

    /// Sleep until woken: by one of the channels, the deadline, or a
    /// signal. Returns at once if that already happened since the wait was
    /// armed. Re-arms it before returning, ready for the next check.
    pub fn sleep(&self) {
        schedule(Switch::Block);
        with_running(|thread| thread.waiting = false);
        self.arm();
    }
}

impl Drop for Wait {
    fn drop(&mut self) {
        with_running(|thread| {
            thread.armed = false;
            thread.wait_channels = self.outer_channels;
            thread.wait_channel_count = self.outer_channel_count;
            thread.wake_at = self.outer_wake_at;
        });
    }
}

/// Run `f` on the running thread's wait state. Unlike `with_current_thread`
/// this leaves CR3 alone: it only touches fields stored inline in the
/// scheduler's static table, mapped in every address space.
fn with_running<R>(f: impl FnOnce(&mut Thread) -> R) -> R {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        f(state.threads[current].as_mut().expect("current thread missing from thread table"))
    })
}

/// Wake every thread waiting on `channel`. Callable from anywhere,
/// interrupt handlers included, under any address space.
pub fn wake(channel: Channel) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        if let Some(state) = guard.as_mut() {
            wake_channel(state, channel);
        }
    })
}

fn wake_channel(state: &mut SchedulerState, channel: Channel) {
    for slot in 0..state.top {
        let watching = state.threads[slot].as_ref().is_some_and(|thread| {
            thread.armed && thread.wait_channels[..thread.wait_channel_count].contains(&channel)
        });
        if watching {
            wake_slot(state, slot);
        }
    }
}

/// Wake at most `max` threads waiting on `channel` (`futex` FUTEX_WAKE),
/// returning how many it woke. Only waiters whose bits (`set_futex_wait`)
/// share one with `bitset` count, and each one woken is told so
/// (`futex_woken`), so its wait succeeds even if a signal or its timeout
/// came too.
pub fn wake_futex(channel: Channel, max: usize, bitset: u32) -> usize {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return 0 };
        let mut count = 0;
        for slot in 0..state.top {
            if count >= max {
                break;
            }
            let watching = state.threads[slot].as_ref().is_some_and(|thread| {
                thread.armed
                    && thread.futex_bitset & bitset != 0
                    && thread.wait_channels[..thread.wait_channel_count].contains(&channel)
            });
            if watching {
                if let Some(thread) = state.threads[slot].as_mut() {
                    thread.futex_woken = true;
                }
                wake_slot(state, slot);
                count += 1;
            }
        }
        count
    })
}

/// Before a futex wait is armed: the bits it waits for, and not woken yet.
pub fn set_futex_wait(bitset: u32) {
    with_running(|thread| {
        thread.futex_bitset = bitset;
        thread.futex_woken = false;
    });
}

/// Whether a futex wake reached the running thread since `set_futex_wait`.
pub fn futex_woken() -> bool {
    with_running(|thread| thread.futex_woken)
}

/// Move at most `max` threads waiting on `from` to waiting on `to`
/// instead, without waking them (`futex` FUTEX_REQUEUE). Returns how many.
pub fn requeue(from: Channel, to: Channel, max: usize) -> usize {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return 0 };
        let mut count = 0;
        for thread in state.threads.iter_mut().flatten() {
            if count >= max {
                break;
            }
            if !thread.armed {
                continue;
            }
            let watched = thread.wait_channel_count;
            if let Some(channel) = thread.wait_channels[..watched].iter_mut().find(|c| **c == from) {
                *channel = to;
                count += 1;
            }
        }
        count
    })
}

/// Wake thread `pid`, whatever it waits for: it looks again.
pub fn wake_thread(pid: Pid) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        if let Some(state) = guard.as_mut()
            && let Some(slot) = slot_of(state, pid)
        {
            wake_slot(state, slot);
        }
    })
}

/// Disarm thread `slot`'s wait, and put it back in the ready queue if it
/// was asleep.
fn wake_slot(state: &mut SchedulerState, slot: ThreadId) {
    let Some(thread) = state.threads[slot].as_mut() else { return };
    thread.armed = false;
    if thread.blocked {
        thread.blocked = false;
        state.make_ready(slot);
    } else {
        state.call_thread(slot); // it may have a signal, or have to end
    }
}

/// From the timer interrupt: wake the threads whose deadlines have passed.
fn wake_expired() {
    let now = crate::time::uptime_nanos();
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return };
        for slot in 0..state.top {
            let due = state.threads[slot]
                .as_ref()
                .is_some_and(|thread| thread.armed && thread.wake_at != 0 && now >= thread.wake_at);
            if due {
                wake_slot(state, slot);
            }
        }
        fire_itimers(state, now);
    })
}

/// Send SIGALRM to every process whose ITIMER_REAL is due, as
/// `it_real_fn` does, and set it going again by its interval. (Linux sets
/// it going again once the signal is taken; here it's at once.) A timer
/// whose process is gone is dropped.
fn fire_itimers(state: &mut SchedulerState, now: u64) {
    for i in 0..MAX_THREADS {
        let timer = state.itimers[i];
        if timer.tgid == 0 || timer.real_at == 0 || now < timer.real_at {
            continue;
        }
        let Some(target) = signal_target(state, timer.tgid, crate::signal::SIGALRM) else {
            state.itimers[i] = NO_ITIMERS;
            continue;
        };
        let info = SigInfo::from_process(crate::signal::SI_KERNEL, 0, 0);
        post_signal(state, target, crate::signal::SIGALRM, info);
        let entry = &mut state.itimers[i];
        entry.real_at = if timer.real_interval == 0 {
            0
        } else {
            let next = timer.real_at.saturating_add(timer.real_interval);
            if next <= now { now.saturating_add(timer.real_interval) } else { next }
        };
    }
}

/// The running process's interval timer `which` (0 ITIMER_REAL, 1
/// ITIMER_VIRTUAL, 2 ITIMER_PROF): (time left, interval), in nanoseconds.
/// A real timer that's due but hasn't fired yet has 1 µs left, as
/// `itimer_get_remtime` says.
pub fn get_itimer(which: usize) -> (u64, u64) {
    let now = crate::time::uptime_nanos();
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let tgid = running_tgid(state);
        let Some(timer) = state.itimers.iter().find(|t| t.tgid == tgid) else { return (0, 0) };
        match which {
            0 if timer.real_at == 0 => (0, timer.real_interval),
            0 => (timer.real_at.saturating_sub(now).max(1000), timer.real_interval),
            _ => timer.cpu[which - 1],
        }
    })
}

/// Set the running process's interval timer `which` to `value` (0
/// disarms it), going again every `interval`; returns what it was, as
/// `get_itimer` gives it.
pub fn set_itimer(which: usize, value: u64, interval: u64) -> (u64, u64) {
    let old = get_itimer(which);
    let now = crate::time::uptime_nanos();
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let tgid = running_tgid(state);
        let index = match state.itimers.iter().position(|t| t.tgid == tgid) {
            Some(index) => index,
            None if value == 0 => return,
            None => {
                // An unused entry, or one whose process has gone.
                let free = (0..MAX_THREADS).find(|&i| {
                    let t = state.itimers[i].tgid;
                    t == 0 || process_slot(state, t).is_none()
                });
                let Some(free) = free else { return };
                state.itimers[free] = Itimers { tgid, ..NO_ITIMERS };
                free
            }
        };
        let entry = &mut state.itimers[index];
        match which {
            0 => {
                entry.real_at = if value == 0 { 0 } else { now.saturating_add(value).max(1) };
                entry.real_interval = if value == 0 { 0 } else { interval };
            }
            _ => entry.cpu[which - 1] = (value, interval),
        }
    });
    old
}

/// The running thread's process id, under the scheduler's lock.
fn running_tgid(state: &SchedulerState) -> Pid {
    let current = state.current();
    state.threads[current]
        .as_ref()
        .map(|t| t.tgid)
        .filter(|&t| t != 0)
        .unwrap_or_else(|| pack_pid(current, state.slot_generations[current]))
}

/// Terminate the calling thread involuntarily — a fault, not a clean
/// `exit()` — logging `reason` first so the kill is actually visible in
/// the boot log rather than looking identical to a normal exit. Reached
/// from `user_copy::copy_from_user`/`copy_to_user` (src/personality/velora.rs) when a
/// ring-3 program hands a syscall a pointer that isn't safely its own to
/// touch: before this existed, that same situation page-faulted straight
/// into a kernel panic (see `interrupts::page_fault_handler`) — one
/// process's bad pointer taking the whole kernel down with it. Killing
/// just the offending thread instead needs nothing beyond
/// `exit_current_thread` itself: every reclamation it already does (kernel
/// stack, isolated address space, open files, thread-table slot) applies
/// exactly the same whether the thread is exiting on purpose or being cut
/// off mid-syscall.
///
/// Also reached from the CPU exception handlers (`interrupts::
/// user_fault_or_panic`) when a ring-3 program faults — a bad memory
/// access, an illegal instruction, a divide by zero — for the same reason.
/// `reason` takes anything printable, not just a `&str`, so those can
/// include the faulting address without a heap allocation.
///
/// `println!` is safe to call here regardless of which address space is
/// currently active: it only ever touches the VGA buffer, a fixed
/// physical address identity-mapped into every address space this kernel
/// builds, the same reasoning `syscall::sys_write`'s own doc comment
/// already relies on.
pub fn kill_current_thread(reason: impl core::fmt::Display) -> ! {
    crate::println!("[proc]  thread killed: {}", reason);
    // Reported to its parent as killed by SIGSEGV. Whatever it wrote to
    // files so far still reaches the disk (closing does that), as it would
    // on Linux, where it's already in the page cache.
    exit_with_status(crate::signal::SIGSEGV as u32)
}

/// Terminate the calling thread for good: remove it from the round-robin
/// rotation, switch to another ready thread, and (once it's safe — see
/// `reap_zombie`) free its kernel stack and reuse its slot in the thread
/// table. Callable directly by kernel-mode thread bodies, reached from
/// ring 3 via the syscall ABI (`syscall::SYS_EXIT` — see src/personality/velora.rs),
/// or involuntarily via `kill_current_thread` above; either way this is
/// the only place that actually implements it.
///
/// Also frees the physical frames backing an isolated thread's own address
/// space — its L4 table, and whatever `elf::load`/
/// `userspace::map_shellcode_page` mapped into it — via
/// `memory::free_address_space`, once it's safe to (see `reap_zombie`).
/// Reclaiming the kernel stack and thread-table slot is what matters most
/// in practice — it's what makes the slot reusable at all, which is what
/// would otherwise make every process this kernel ever ran a one-way trip
/// through `MAX_THREADS` — but without also freeing an isolated thread's
/// address space, every isolated process would instead be a one-way trip
/// through physical memory itself.
///
/// # Panics
/// If called by the boot thread (id 0 — `kernel_main` never calls this, so
/// this should be unreachable). There's always something else to run: the
/// core's idle thread, if nothing more.
pub fn exit_current_thread() -> ! {
    // First for those who wait for it by a handle: that takes the heap.
    if let Some(waitable) = with_running(|thread| thread.waitable.take()) {
        with_kernel_page_table(move || waitable.ended());
    }
    // There's room for one dead thread (`zombie`), so the one before has to
    // be gone. It's freed with interrupts on, if they were, so another
    // thread may exit just after: look again once nothing can come between.
    // (Overwritten, that one would keep its slot and memory for good.)
    let interrupts_were_enabled = interrupts::are_enabled();
    let mut guard = loop {
        reap_zombie();
        interrupts::disable();
        let guard = SCHEDULER.lock();
        if guard.as_ref().is_some_and(|state| state.cores[this_core::number()].zombie.is_none()) {
            break guard;
        }
        drop(guard);
        if interrupts_were_enabled {
            interrupts::enable();
        }
    };
    let state = guard.as_mut().expect("scheduler not initialized");

    let id = state.current();
    assert_ne!(id, 0, "the boot thread can't exit");
    vfork_done(state);
    // Whoever waits for the process may write to its program next, but its
    // memory is freed only later.
    if let Some(table) = state.threads[id].as_ref().and_then(|thread| thread.page_table) {
        let others = state.threads[..state.top].iter().enumerate();
        let mut others = others.filter_map(|(slot, thread)| thread.as_ref().filter(|thread| slot != id && !thread.exited));
        if !others.any(|thread| thread.page_table == Some(table)) {
            crate::memory::unmap_program(table, crate::memory::physical_memory_offset());
        }
    }
    record_exit(state, id);

    // Not pushed back into ready_queue — that omission is what actually
    // removes this thread from rotation for good.
    let next = state.take_ready().unwrap_or(state.this_core().idle);
    assert_ne!(next, NO_THREAD, "exit_current_thread: no other thread left to run");
    state.this_core().zombie = Some(id);
    charge(state, id);

    let old_stack_slot = {
        let dying_thread = state.threads[id]
            .as_mut()
            .expect("current thread missing from thread table");
        dying_thread.exited = true;
        // Never read again (this thread is never resumed), but switch_to
        // unconditionally writes through this pointer, so it still has to
        // point somewhere valid.
        &mut dying_thread.stack_pointer as *mut u64
    };
    let (new_stack, new_page_table) = switch_in(state, next);

    // Same reasoning as schedule()'s own drop(guard): switch_to leaves via
    // a raw `ret` that never returns here, so a held guard would never
    // unlock.
    drop(guard);

    unsafe {
        context::switch_to(old_stack_slot, new_stack, new_page_table);
    }

    // Unlike schedule()'s call to switch_to, this one is never resumed —
    // this thread's slot is a zombie now, permanently absent from
    // ready_queue, so nothing will ever switch back into it.
    unreachable!("exit_current_thread: a thread that already exited was resumed");
}

/// If a previous call to `exit_current_thread()` left a thread's slot
/// pending cleanup, free its kernel stack (and, if it was an isolated
/// thread, its own address space) and clear the slot now. Safe to call
/// unconditionally from here: reaching a scheduling decision at all means
/// the *previous* zombie's own `switch_to` call already handed control away
/// for good, so nothing is still executing on the stack (or under the
/// address space) this is about to free.
///
/// Runs as its own short lock scope, separate from `schedule()`'s and
/// `exit_current_thread()`'s own — same reason `spawn()`'s allocation
/// happens before it takes `SCHEDULER`'s lock: the global allocator has
/// its own internal lock, and there's no reason to hold two at once
/// longer than necessary.
///
/// Every core's: they have the lock until they've switched away.
fn reap_zombie() {
    while reap_one() {}
}

/// Free one core's, if there is one.
fn reap_one() -> bool {
    let reaped: Option<(Thread, PhysFrame, bool)> = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let zombie_id = this_core::numbers(this_core::used()).find_map(|core| state.cores[core].zombie.take())?;
        let dead = state.threads[zombie_id].take()?;
        trim_top(state);
        // Another thread of its process still runs in its address space.
        let shared = dead.page_table.is_some_and(|table| {
            state.threads[..state.top].iter().flatten().any(|t| t.page_table == Some(table))
        });
        // Its kernel stack comes out of that address space now, under the
        // lock, in the same step as its slot empties. Done later, a thread
        // of the process that saw the slot empty could free the address
        // space first (`execve` waits for exactly that, then frees the old
        // one), handing the stack's frames, which are heap memory, to the
        // frame allocator too: the next thread given that heap block as its
        // stack would then have it zeroed under it. Touches only page
        // tables, reached through the physical-memory mapping every
        // address space has.
        if let (Some(table), true) = (dead.page_table, shared) {
            let base = dead.stack_base as u64;
            memory::unmap_borrowed(table, base..base + dead.stack_size as u64, memory::physical_memory_offset());
        }
        Some((dead, state.kernel_page_table, shared))
    });

    let Some((thread, kernel_page_table, shared)) = reaped else {
        return false;
    };

    // Whichever thread was actually running when this function got called
    // (not the zombie itself — it was already switched away from, in an
    // earlier call) might have been an isolated one, meaning CR3 right now
    // could be pointing at an address space that doesn't map the kernel
    // heap at all (see `memory::new_address_space`) — and both the stack
    // deallocation below and `memory::free_address_space` touch the heap
    // (the allocator's own free list, and — for the latter — its internal
    // `Vec`-backed frame free list too). Forcing CR3 back to the shared
    // kernel address space first makes that safe unconditionally; it's a
    // no-op (beyond a redundant TLB flush) whenever the running thread
    // wasn't isolated to begin with. Sound because every thread's own
    // kernel stack — this one included, whatever it's currently running on
    // — is mapped identically under every address space this kernel ever
    // builds (`scheduler::spawn_isolated` maps it in specifically so this
    // kind of switch is always safe), so nothing about the code or stack
    // still executing right here becomes unreachable.
    let (caller_page_table, cr3_flags) = Cr3::read();
    unsafe { Cr3::write(kernel_page_table, cr3_flags) };
    free_zombie(thread, shared);
    // Put back whatever the caller was running under: `schedule` can
    // return without switching (nothing else to run, or a wait that was
    // already woken), and its caller may be about to touch user memory.
    unsafe { Cr3::write(caller_page_table, cr3_flags) };
    true
}

/// The freeing half of `reap_zombie`, under the kernel's page table.
///
/// `shared`: other threads still use its address space, so only this
/// thread's kernel stack is unmapped from it, and the rest stays.
fn free_zombie(thread: Thread, shared: bool) {
    // Computed before the stack itself is freed below, purely as a range of
    // *addresses* — nothing here dereferences it. Passed on to
    // `memory::free_address_space` so it can recognize (and skip) the leaf
    // frames of this exact range wherever they're also mapped into the
    // thread's own isolated address space — see that function's doc comment
    // on `borrowed_data_range` for why: they're the same physical frames
    // `alloc::alloc::dealloc`, right below, is about to hand back to the
    // heap allocator, not `frame_allocator`'s to reclaim a second time.
    let stack_addr = thread.stack_base as u64;
    let stack_range = stack_addr..stack_addr + thread.stack_size as u64;

    // If `shared`, `reap_zombie` has already unmapped the stack from the
    // address space other threads still use, before it goes back to the
    // heap, which might hand the same memory to a new thread whose stack
    // is mapped there next.
    let layout = Layout::from_size_align(thread.stack_size, 4096).unwrap();
    unsafe { alloc::alloc::dealloc(thread.stack_base, layout) };

    if let (Some(page_table), false) = (thread.page_table, shared) {
        unsafe {
            memory::free_address_space(
                page_table,
                memory::physical_memory_offset(),
                stack_range,
                &mut memory::GlobalFrameAllocator,
            );
        }
    }
}

/// The running thread, `slot`, is about to be switched away from: count its
/// time.
fn charge(state: &mut SchedulerState, slot: ThreadId) {
    let now = unsafe { core::arch::x86_64::_rdtsc() };
    let kind = time_kind(state, slot);
    let core = state.this_core();
    let ran = now.wrapping_sub(core.switched_in);
    core.switched_in = now;
    core.totals[kind] += ran;
    state.switches += 1;
    if let Some(thread) = state.threads[slot].as_mut().filter(|thread| !thread.idle) {
        thread.cpu_cycles += ran;
    }
}

/// Where the time of the thread in `slot` goes in `OnCore::totals`.
fn time_kind(state: &SchedulerState, slot: ThreadId) -> usize {
    match state.threads[slot].as_ref() {
        Some(thread) if thread.idle => 2, // it halts the core
        Some(thread) if thread.page_table.is_some() => 0,
        _ => 1,
    }
}

/// Make `next` this core's thread, all but its stack and page tables, which
/// this gives for `context::switch_to`.
fn switch_in(state: &mut SchedulerState, next: ThreadId) -> (u64, u64) {
    state.this_core().current = next;
    let next_thread = state.threads[next]
        .as_ref()
        .expect("next thread missing from thread table");
    let own_table = next_thread.page_table.unwrap_or(state.kernel_page_table);
    this_core::block().table.store(own_table.start_address().as_u64(), Ordering::Relaxed);
    // Unlike the CR3 write (handled inside switch_to itself — see its doc
    // comment for why), updating RSP0 doesn't change what's currently
    // accessible, so there's no ordering hazard in doing it here, as
    // plain Rust, before the actual switch.
    unsafe {
        gdt::set_rsp0(VirtAddr::new(next_thread.kernel_stack_top));
    }
    // Only canonical values are ever stored (see `set_current_fs_base`).
    FsBase::write(VirtAddr::new_truncate(next_thread.fs_base));
    set_gs_base(next_thread.gs_base);
    next_thread.fpu_state.restore();
    set_running_personality(next_thread.personality);
    (next_thread.stack_pointer, next_thread.resume_cr3.unwrap_or(own_table).start_address().as_u64())
}

/// Pick the next ready thread and switch to it, if there is one besides
/// the one already running.
///
/// Interrupts are deliberately *not* restored immediately after
/// `switch_to` the way a plain `without_interrupts(...)` call would: this
/// function doesn't actually return to its caller until this same thread
/// is scheduled back in, possibly much later, so the restore has to happen
/// *after* that point — see the comment below `switch_to` for why.
fn schedule(how: Switch) {
    // Not from the timer interrupt: freeing takes the heap's lock, which
    // the interrupted code (a syscall, now that they run with interrupts
    // on) might be holding.
    if how != Switch::Preempt {
        reap_zombie();
    }

    let interrupts_were_enabled = interrupts::are_enabled();
    interrupts::disable();

    let mut guard = SCHEDULER.lock();
    let state = match guard.as_mut() {
        Some(state) => state,
        // Called before `init()` (shouldn't happen once boot reaches the
        // point of enabling interrupts) — nothing to schedule yet.
        None => {
            drop(guard);
            if interrupts_were_enabled {
                interrupts::enable();
            }
            return;
        }
    };

    let previous = state.current();
    // A core's idle thread never sleeps, which is what guarantees that a
    // sleeping thread always has something to switch to.
    let (sleepless, armed) = {
        let thread = state.threads[previous].as_ref().expect("current thread missing from thread table");
        // Woken (or its deadline passed) while it was still checking
        // whether it needed to sleep: it goes round and checks again.
        (thread.idle, thread.armed && !(thread.wake_at != 0 && crate::time::uptime_nanos() >= thread.wake_at))
    };
    let blocking = how == Switch::Block && armed && !sleepless;
    // (The boot thread, which is to be the first core's idle thread, lets
    // others run instead: what it's waiting for may need them to.)
    if how == Switch::Block && !armed {
        drop(guard);
        if interrupts_were_enabled {
            interrupts::enable();
        }
        return;
    }

    let idle = state.this_core().idle;
    let has_to_go = blocking || !state.may_run(previous, this_core::number());
    let next = match state.take_ready() {
        Some(id) => id,
        None if has_to_go && idle != NO_THREAD => idle,
        None => {
            // No other thread wants to run right now. (While Velora starts,
            // a thread trying to sleep always finds one: the boot thread
            // never sleeps, so it's in the queue whenever anything else is
            // running.)
            assert!(!blocking, "nothing to run while a thread sleeps");
            drop(guard);
            if interrupts_were_enabled {
                interrupts::enable();
            }
            return;
        }
    };
    if !blocking && previous != idle {
        // A thread preempted while armed stays in the queue: it may be
        // holding a lock its waker needs, and only its own `Wait::sleep`
        // takes it off.
        state.make_ready(previous);
    }
    charge(state, previous);

    let old_stack_slot = {
        let previous_thread = state.threads[previous]
            .as_mut()
            .expect("current thread missing from thread table");
        previous_thread.fs_base = FsBase::read().as_u64();
        previous_thread.gs_base = GsBase::read().as_u64();
        previous_thread.fpu_state.save();
        if blocking {
            previous_thread.blocked = true;
            previous_thread.waiting = true;
        }
        previous_thread.resume_cr3 = Some(Cr3::read().0);
        &mut previous_thread.stack_pointer as *mut u64
    };
    let (new_stack, new_page_table) = switch_in(state, next);

    // Unlock before the switch: holding a spin::Mutex guard across
    // switch_to would deadlock the first time anything tried to lock
    // SCHEDULER again (the guard's Drop — its unlock — would never run,
    // since switch_to leaves via a raw `ret`, never returning here to run
    // the rest of this scope). Sound only because interrupts stay disabled
    // (see above) for the rest of this function: nothing can mutate
    // `threads` in the gap between dropping the guard and using these raw
    // pointers.
    drop(guard);

    unsafe {
        context::switch_to(old_stack_slot, new_stack, new_page_table);
    }

    // Execution only reaches here once this exact thread has been
    // scheduled back in — that can happen much later, and via a
    // completely different call to `schedule()` than the one that switched
    // it away. Restore interrupts to what *this* thread had before it
    // called schedule(): for a voluntary yield_now() that's normally
    // enabled; for a tick()-triggered preemption it's already disabled,
    // and should stay that way here — we're still conceptually inside that
    // original timer ISR call, and its own eventual `iretq` (not this) is
    // what correctly restores this thread's true pre-interrupt state.
    if interrupts_were_enabled {
        interrupts::enable();
    }
}

// ------------------------------------------------------------------
// Processes: parents, exit status, wait, signals, fork and exec.
// ------------------------------------------------------------------

/// Whether `pid` names a thread that's still running.
fn slot_of(state: &SchedulerState, pid: Pid) -> Option<ThreadId> {
    let (slot, generation) = unpack_pid(pid);
    (slot < MAX_THREADS && state.threads[slot].is_some() && state.slot_generations[slot] == generation)
        .then_some(slot)
}

/// Bookkeeping for thread `id`, which is exiting: its children go to init
/// (`INIT_PID`), their unclaimed exit records go, and its own exit is
/// recorded for its parent, who also gets the process's exit signal
/// (usually SIGCHLD).
fn record_exit(state: &mut SchedulerState, id: ThreadId) {
    let tgid = state.threads[id].as_ref().map_or(0, |t| t.tgid);
    if (0..state.top).any(|slot| is_sibling(state, slot, tgid, id)) {
        return; // only this thread ends: the process goes on
    }
    let me = if tgid != 0 { tgid } else { pack_pid(id, state.slot_generations[id]) };
    // A slot held for its `execve` that didn't happen (see `held`).
    for held in state.held.iter_mut().filter(|h| **h == me) {
        *held = 0;
    }
    let (parent, pgid, status, exit_signal, uid) = {
        let thread = state.threads[id].as_ref().expect("exiting thread missing");
        (thread.parent, thread.pgid, thread.exit_status, thread.exit_signal, thread.credentials.user.real)
    };
    // Groups this exit might orphan (see `hang_up_orphaned`): its own and
    // its children's, noting which were orphaned already.
    let mut groups = [(0 as Pid, false); MAX_THREADS + 1];
    let mut group_count = 0;
    for group in core::iter::once(pgid).chain(state.threads[..state.top].iter().flatten().filter(|t| t.parent == me).map(|t| t.pgid)) {
        if !groups[..group_count].iter().any(|&(g, _)| g == group) {
            groups[group_count] = (group, group_orphaned(state, group, None));
            group_count += 1;
        }
    }
    // Init adopts the orphans, as on Linux (there are no subreapers here),
    // and collects their exits: none are recorded for it.
    for thread in state.threads.iter_mut().flatten() {
        if thread.parent == me {
            thread.parent = INIT_PID;
        }
    }
    for &(group, was_orphaned) in &groups[..group_count] {
        if !was_orphaned {
            hang_up_orphaned(state, group, id);
        }
    }
    for record in state.exited.iter_mut() {
        if record.is_some_and(|r| r.parent == me) {
            *record = None;
        }
    }
    wake_channel(state, exit_channel(me));
    if parent == 0 || parent == INIT_PID {
        return;
    }
    if let Some(parent_slot) = signal_target(state, parent, crate::signal::SIGCHLD) {
        use crate::signal::{SA_NOCLDWAIT, SIGCHLD, SIG_IGN};
        let action = state.threads[parent_slot].as_ref().map(|t| t.signals.actions[SIGCHLD as usize - 1]).unwrap_or_default();
        // A parent ignoring SIGCHLD, or asking with SA_NOCLDWAIT, has its
        // children reaped at once: no exit status is kept for `wait`, which
        // then waits for the others and finds NoChildren once all are gone, as
        // on Linux. (Otherwise they'd fill the table of exit records.)
        // Only for children that end with SIGCHLD, as on Linux.
        let reap_at_once =
            exit_signal == SIGCHLD && (action.handler == SIG_IGN || action.flags & SA_NOCLDWAIT != 0);
        if !reap_at_once
            && let Some(free) = state.exited.iter_mut().find(|r| r.is_none())
        {
            *free = Some(ExitRecord { pid: me, parent, pgid, clone_child: exit_signal != SIGCHLD, status });
        }
        // `status` is an exit code << 8, or the signal that ended it.
        let info = if status & 0x7f == 0 {
            SigInfo { code: crate::signal::CLD_EXITED, pid: me as u32, uid, status: (status >> 8 & 0xff) as i32, addr: 0 }
        } else {
            SigInfo { code: crate::signal::CLD_KILLED, pid: me as u32, uid, status: (status & 0x7f) as i32, addr: 0 }
        };
        // The exit signal goes to a thread that doesn't block it, which
        // isn't always the one SIGCHLD would pick.
        let mut signalled = parent_slot;
        if exit_signal != 0
            && let Some(target) = signal_target(state, parent, exit_signal)
            && let Some(parent_thread) = state.threads[target].as_mut()
            && !parent_thread.signals.ignored(exit_signal)
        {
            parent_thread.signals.post(exit_signal, info);
            signalled = target;
        }
        wake_channel(state, child_change_channel(parent));
        // The signal, for a parent in rt_sigsuspend or any other wait.
        wake_slot(state, signalled);
    }
}

/// End the running process with `status` (in `wait`'s encoding: an exit
/// code shifted left 8, or a signal number), closing its files first.
///
/// Ends every thread of the process (`exit_group`): the others are told to
/// end, and its descriptors are closed here, for all of them, so none of
/// that happens later from wherever they happen to stop.
///
/// A thread that was told to end already (see `zap_siblings`) only ends
/// itself: the process's exit, or another thread's `execve`, is under way.
pub fn exit_with_status(status: u32) -> ! {
    interrupts::enable(); // as in `exit_thread`
    if !zap_siblings(Some(status), false) {
        exit_thread(None);
    }
    with_kernel_page_table(|| {
        crate::file::close_all();
        crate::tty::leave(true);
    });
    exit_current_thread()
}

/// End just the running thread (`exit`). Its copies of the descriptors go;
/// the process's files close only if no other thread is left. If it was
/// the last thread, `status` is the process's exit status; `None` keeps
/// the one already set (a thread ending because another one ended the
/// process).
pub fn exit_thread(status: Option<u32>) -> ! {
    // They're off if it ends in an interrupt that came while its program ran
    // (a fault, or the timer that found a signal for it). It holds nothing
    // then, and closing its files may mean waiting for whoever has one locked,
    // who may wait for the disk: with them off on the first core, neither the
    // disk's interrupt nor the clock's would ever come.
    interrupts::enable();
    if let Some(status) = status {
        // Told to end while it was ending by itself: the process's status
        // is set already, and this thread may be the last one out.
        with_current_thread(|thread| {
            if !thread.zapped {
                thread.exit_status = status;
            }
        });
    }
    with_kernel_page_table(|| {
        drop(fd_take_own());
        if !has_sibling_threads() {
            crate::locks::process_ended(current_tgid());
            crate::display::process_ended(current_tgid());
        }
        // A thread ended by another needn't: whoever ended it did, and it
        // may be ending from the timer interrupt, where disk I/O can't go.
        if status.is_some() {
            crate::cache::sync_shared();
        }
    });
    exit_current_thread()
}

/// The parent of the running process (0 if none).
pub fn current_parent() -> Pid {
    with_current_thread(|thread| thread.parent)
}

/// `getpgid(pid)` (0 for the caller). `None` if there's no such process.
pub fn pgid_of(pid: Pid) -> Option<Pid> {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref()?;
        let slot = if pid == 0 { state.current() } else { process_slot(state, pid)? };
        state.threads[slot].as_ref().map(|t| t.pgid)
    })
}

/// The session process group `pgid` is in, if any process is in it
/// (for TIOCSPGRP).
pub fn group_session(pgid: Pid) -> Option<Pid> {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref()?;
        state.threads[..state.top].iter().flatten().find(|t| t.pgid == pgid && t.page_table.is_some()).map(|t| t.sid)
    })
}

/// Whether any process is still in session `sid` (for TIOCSCTTY: a
/// terminal whose session has gone is free to take).
pub fn session_exists(sid: Pid) -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        guard.as_ref().is_some_and(|state| state.threads[..state.top].iter().flatten().any(|t| t.sid == sid && t.page_table.is_some()))
    })
}

/// `getsid(0)`.
pub fn current_sid() -> Pid {
    with_current_thread(|thread| thread.sid)
}

/// `setpgid(pid, pgid)`: move the caller or one of its children into
/// process group `pgid` (0 meaning a new group named after the process),
/// with Linux's checks (`kernel/sys.c`):
/// - a negative `pgid` is InvalidArgument;
/// - `pid` must be the caller or a child of its (NoSuchProcess), and a process,
///   not another thread of one (InvalidArgument);
/// - a child must be in the caller's session (NotPermitted) and not have run
///   `execve` since its fork (AccessDenied);
/// - a session leader can't move (NotPermitted);
/// - a group other than the process's own must already exist in the
///   caller's session (NotPermitted).
pub fn set_pgid(pid: u64, pgid: u64) -> Result<(), Error> {
    // Both are pid_t: an int.
    let (pid, pgid) = (pid as u32 as i32 as i64, pgid as u32 as i32 as i64);
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().ok_or(Error::NoSuchProcess)?;
        let current = state.current();
        let me = state.threads[current].as_ref().map(|t| t.tgid).filter(|&t| t != 0)
            .unwrap_or_else(|| pack_pid(current, state.slot_generations[current]));
        let target = if pid == 0 { me } else { pid as Pid };
        let pgid = if pgid == 0 { target as i64 } else { pgid };
        if pgid < 0 {
            return Err(Error::InvalidArgument);
        }
        let pgid = pgid as Pid;
        // A thread's own id that isn't its process's: InvalidArgument.
        if pid > 0
            && let Some(slot) = slot_of(state, target)
            && !state.is_zombie(slot)
            && state.threads[slot].as_ref().is_some_and(|t| t.tgid != 0 && t.tgid != target)
        {
            return Err(Error::InvalidArgument);
        }
        let slot = process_slot(state, target).ok_or(Error::NoSuchProcess)?;
        let my_sid = state.threads[current].as_ref().map_or(0, |t| t.sid);
        let thread = state.threads[slot].as_ref().ok_or(Error::NoSuchProcess)?;
        if thread.parent == me && target != me {
            if thread.sid != my_sid {
                return Err(Error::NotPermitted);
            }
            if thread.execed {
                return Err(Error::AccessDenied);
            }
        } else if target != me {
            return Err(Error::NoSuchProcess);
        }
        if thread.sid == target {
            return Err(Error::NotPermitted); // a session leader
        }
        if pgid != target {
            let exists = state.threads[..state.top].iter().enumerate().any(|(slot, t)| {
                !state.is_zombie(slot) && t.as_ref().is_some_and(|t| t.page_table.is_some() && t.pgid == pgid && t.sid == my_sid)
            });
            if !exists {
                return Err(Error::NotPermitted);
            }
        }
        state.threads[slot].as_mut().ok_or(Error::NoSuchProcess)?.pgid = pgid;
        sync_group(state, slot, false);
        Ok(())
    })
}

/// `setsid()`: the caller starts a new session and process group, both
/// named after itself, and returns its pid. NotPermitted if it leads a session
/// already, or a process group named after it exists (it leads a group,
/// or did and some of the group is left), as on Linux.
pub fn set_sid() -> Result<Pid, Error> {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let me = state.threads[current].as_ref().map(|t| t.tgid).filter(|&t| t != 0)
            .unwrap_or_else(|| pack_pid(current, state.slot_generations[current]));
        let leader = state.threads[current].as_ref().is_some_and(|t| t.sid == me);
        let group_exists = state.threads[..state.top].iter().enumerate()
            .any(|(slot, t)| !state.is_zombie(slot) && t.as_ref().is_some_and(|t| t.pgid == me));
        if leader || group_exists {
            return Err(Error::NotPermitted);
        }
        let thread = state.threads[current].as_mut().expect("current thread missing");
        thread.sid = me;
        thread.pgid = me;
        sync_group(state, current, false);
        Ok(me)
    })
}

/// Whether the running thread may send thread `slot` `signal` (Linux's
/// `check_kill_permission`): its own process always; SIGCONT anywhere in
/// its session, for a shell to continue its jobs; else by who they are.
fn may_signal(state: &SchedulerState, slot: ThreadId, signal: u8) -> bool {
    let (Some(me), Some(target)) = (state.threads[state.current()].as_ref(), state.threads[slot].as_ref()) else { return false };
    (me.tgid != 0 && me.tgid == target.tgid)
        || slot == state.current()
        || me.credentials.may_signal(&target.credentials)
        || (signal == crate::signal::SIGCONT && me.sid == target.sid)
}

/// What sending a signal came to, for the processes it was meant for.
#[derive(Clone, Copy, Default)]
pub struct Sent {
    /// How many there were.
    pub found: usize,
    /// How many of them the sender may signal, which got it.
    pub allowed: usize,
}

/// Send `signal` (0: none, only see if it could be) to thread `slot`, if
/// the running thread may, and note in `sent` what came of it.
fn send(state: &mut SchedulerState, slot: ThreadId, signal: u8, info: SigInfo, sent: &mut Sent) {
    sent.found += 1;
    if may_signal(state, slot, signal) {
        sent.allowed += 1;
        if signal != 0 {
            post_signal(state, slot, signal, info);
        }
    }
}

/// `kill`: send `signal` to process `pid`, as the running thread.
pub fn send_to_pid(pid: Pid, signal: u8, info: SigInfo) -> Sent {
    interrupts::without_interrupts(|| {
        let mut sent = Sent::default();
        let mut guard = SCHEDULER.lock();
        if let Some(state) = guard.as_mut()
            && let Some(slot) = signal_target(state, pid, signal.max(1))
        {
            send(state, slot, signal, info, &mut sent);
        }
        sent
    })
}

/// Mark `signal` pending for process `pid`, with `info` for a handler.
/// False if there's no such process. From the kernel: it may.
pub fn signal_pid(pid: Pid, signal: u8, info: SigInfo) -> bool {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return false };
        let Some(slot) = signal_target(state, pid, signal) else { return false };
        post_signal(state, slot, signal, info);
        true
    })
}

/// Whether a process that has exited but not been waited for (a zombie)
/// is process `pid`, or, with `group`, is in process group `pid`. Linux
/// keeps a zombie's pid, so `kill` finds it (and does nothing to it).
pub fn zombie_exists(pid: Pid, group: bool) -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let Some(state) = guard.as_ref() else { return false };
        state.exited.iter().flatten().any(|record| if group { record.pgid == pid } else { record.pid == pid })
    })
}

/// `kill(-1, signal)`: mark `signal` pending for every process but the
/// kernel's own threads, process 1 and `except` (the sender), as Linux
/// does.
pub fn send_to_all(signal: u8, info: SigInfo, except: Pid) -> Sent {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return Sent::default() };
        let mut done = [0 as Pid; MAX_THREADS];
        let mut count = 0;
        let mut sent = Sent::default();
        for slot in 0..state.top {
            let Some(thread) = state.threads[slot].as_ref() else { continue };
            if thread.page_table.is_none() || state.is_zombie(slot) {
                continue;
            }
            let tgid = if thread.tgid != 0 { thread.tgid } else { pack_pid(slot, state.slot_generations[slot]) };
            if tgid == 1 || tgid == except || done[..count].contains(&tgid) {
                continue;
            }
            done[count] = tgid;
            count += 1;
            if let Some(target) = signal_target(state, tgid, signal.max(1)) {
                send(state, target, signal, info, &mut sent);
            }
        }
        sent
    })
}

/// Send `signal` to thread `tid` alone (`tkill`, `tgkill`), which must
/// belong to process `tgid` unless that's 0.
pub fn send_to_thread(tgid: Pid, tid: Pid, signal: u8, info: SigInfo) -> Sent {
    interrupts::without_interrupts(|| {
        let mut sent = Sent::default();
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return sent };
        let Some(slot) = slot_of(state, tid).filter(|&slot| !state.is_zombie(slot)) else { return sent };
        let owner = state.threads[slot].as_ref().map_or(0, |t| t.tgid);
        if tgid == 0 || owner == tgid || tid == tgid {
            send(state, slot, signal, info, &mut sent);
        }
        sent
    })
}

/// Call `f` with a thread of each process in group `group` that takes
/// `signal`.
fn each_in_group(state: &mut SchedulerState, group: Pid, signal: u8, mut f: impl FnMut(&mut SchedulerState, ThreadId)) {
    // Once per process, not per thread.
    let mut done = [0 as Pid; MAX_THREADS];
    let mut count = 0;
    for slot in 0..state.top {
        let Some(thread) = state.threads[slot].as_ref() else { continue };
        if thread.pgid != group || thread.page_table.is_none() || state.is_zombie(slot) {
            continue;
        }
        let tgid = thread.tgid;
        if done[..count].contains(&tgid) {
            continue;
        }
        done[count] = tgid;
        count += 1;
        if let Some(target) = signal_target(state, tgid, signal.max(1)) {
            f(state, target);
        }
    }
}

/// Mark `signal` pending for every process in group `group`: from the
/// kernel (Ctrl+C, a hangup). Returns how many there were.
pub fn signal_group(group: Pid, signal: u8, info: SigInfo) -> usize {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return 0 };
        let mut count = 0;
        each_in_group(state, group, signal, |state, slot| {
            post_signal(state, slot, signal, info);
            count += 1;
        });
        count
    })
}

/// `kill` with a group: send `signal` to every process in it that the
/// running thread may signal.
pub fn send_to_group(group: Pid, signal: u8, info: SigInfo) -> Sent {
    interrupts::without_interrupts(|| {
        let mut sent = Sent::default();
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return sent };
        each_in_group(state, group, signal, |state, slot| send(state, slot, signal, info, &mut sent));
        sent
    })
}

/// Whether process group `group` is orphaned (POSIX): no member has a
/// parent in another group of the same session, so no shell is left that
/// could continue it. `exiting` is a thread on its way out, counted as
/// gone already. A group with no members counts as orphaned.
fn group_orphaned(state: &SchedulerState, group: Pid, exiting: Option<ThreadId>) -> bool {
    let gone = |slot: ThreadId| Some(slot) == exiting || state.is_zombie(slot);
    for slot in 0..state.top {
        let Some(member) = state.threads[slot].as_ref() else { continue };
        if member.pgid != group || member.page_table.is_none() || gone(slot) {
            continue;
        }
        let Some(parent_slot) = process_slot(state, member.parent) else { continue };
        if gone(parent_slot) {
            continue;
        }
        let Some(parent) = state.threads[parent_slot].as_ref() else { continue };
        if parent.pgid != group && parent.sid == member.sid {
            return false;
        }
    }
    true
}

/// `group_orphaned` for the running process's own group.
pub fn current_group_orphaned() -> bool {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let group = state.threads[state.current()].as_ref().map_or(0, |t| t.pgid);
        group_orphaned(state, group, None)
    })
}

/// Thread `exiting` is leaving, and `group` wasn't orphaned before: if
/// it is now, while some of it is stopped, send the group SIGHUP then SIGCONT, as POSIX requires.
/// Nobody is left to continue it otherwise, so it would stay stopped for
/// good.
fn hang_up_orphaned(state: &mut SchedulerState, group: Pid, exiting: ThreadId) {
    let member = |state: &SchedulerState, slot: ThreadId| {
        slot != exiting && state.threads[slot].as_ref().is_some_and(|t| t.pgid == group && t.page_table.is_some())
    };
    let any_stopped = (0..state.top).any(|slot| member(state, slot) && state.threads[slot].as_ref().is_some_and(|t| t.stopped != 0));
    if !any_stopped || !group_orphaned(state, group, Some(exiting)) {
        return;
    }
    for signal in [crate::signal::SIGHUP, crate::signal::SIGCONT] {
        for slot in 0..state.top {
            if member(state, slot) {
                post_signal(state, slot, signal, SigInfo::KERNEL);
            }
        }
    }
}

/// Mark `signal` pending for thread `slot`, with the effects sending it
/// has straight away, whether or not it's blocked or handled (signal(7)):
/// SIGCONT resumes a stopped process and discards pending stop signals; a
/// stop signal discards a pending SIGCONT; SIGKILL ends a stop so the
/// process can go and die. After those, a signal the thread ignores (and
/// doesn't block) goes no further, as on Linux: it isn't left pending.
fn post_signal(state: &mut SchedulerState, slot: ThreadId, signal: u8, info: SigInfo) {
    use crate::signal::{bit, SIGCONT, SIGKILL};
    if signal == SIGCONT || signal == SIGKILL {
        // A stop holds every thread of the process: release the others.
        let tgid = state.threads[slot].as_ref().map_or(0, |t| t.tgid);
        for other in 0..state.top {
            if is_sibling(state, other, tgid, slot) {
                if let Some(thread) = state.threads[other].as_mut() {
                    thread.stopped = 0;
                }
                wake_slot(state, other);
            }
        }
    }
    let Some(thread) = state.threads[slot].as_mut() else { return };
    let mut continued = false;
    if signal == SIGCONT {
        thread.signals.pending &= !crate::signal::STOP_SIGNALS;
        if thread.stopped != 0 {
            thread.stopped = 0;
            thread.stop_unreported = false;
            thread.continue_unreported = true;
            continued = true;
        }
    } else if signal == SIGKILL {
        thread.stopped = 0;
    } else if bit(signal) & crate::signal::STOP_SIGNALS != 0 {
        thread.signals.pending &= !bit(SIGCONT);
    }
    let ignored = thread.signals.ignored(signal);
    if !ignored {
        thread.signals.post(signal, info);
    }
    if continued {
        notify_parent(state, slot);
    }
    if ignored {
        // Ignored (SIGCONT is, by default), it goes no further, but a
        // thread it continued still has to wake to run on, as its
        // siblings did above.
        if continued {
            wake_slot(state, slot);
        }
        return;
    }
    // Whatever it's waiting for, it has to look at the signal: one it
    // ignores just sends it back to sleep.
    wake_slot(state, slot);
}

/// Thread `slot` stopped or was continued: wake its parent's `wait4`, and
/// send it SIGCHLD unless it asked not to hear of stops (SA_NOCLDSTOP).
fn notify_parent(state: &mut SchedulerState, slot: ThreadId) {
    use crate::signal::{SA_NOCLDSTOP, SIGCHLD};
    let Some(parent) = state.threads[slot].as_ref().map(|t| t.parent) else { return };
    let Some(parent_slot) = signal_target(state, parent, SIGCHLD) else { return };
    wake_channel(state, child_change_channel(parent));
    let (pid, stopped, uid) = match state.threads[slot].as_ref() {
        Some(t) => (
            if t.tgid != 0 { t.tgid } else { pack_pid(slot, state.slot_generations[slot]) },
            t.stopped,
            t.credentials.user.real,
        ),
        None => return,
    };
    let info = if stopped != 0 {
        SigInfo { code: crate::signal::CLD_STOPPED, pid: pid as u32, uid, status: stopped as i32, addr: 0 }
    } else {
        SigInfo { code: crate::signal::CLD_CONTINUED, pid: pid as u32, uid, status: crate::signal::SIGCONT as i32, addr: 0 }
    };
    let Some(parent_thread) = state.threads[parent_slot].as_mut() else { return };
    if parent_thread.signals.actions[SIGCHLD as usize - 1].flags & SA_NOCLDSTOP == 0 {
        if !parent_thread.signals.ignored(SIGCHLD) {
            parent_thread.signals.post(SIGCHLD, info);
        }
        wake_slot(state, parent_slot);
    }
}

/// Stop the running process with stop signal `signal`: it's marked
/// stopped and its parent told; `process::stop` then sleeps until it's
/// continued.
pub fn stop_current(signal: u8) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let thread = state.threads[current].as_mut().expect("current thread missing");
        thread.stopped = signal;
        thread.stop_unreported = true;
        thread.continue_unreported = false;
        // The whole process stops: its other threads stop when they next
        // return towards ring 3 (`process::wait_while_stopped`).
        let tgid = thread.tgid;
        for slot in 0..state.top {
            if is_sibling(state, slot, tgid, current) {
                if let Some(sibling) = state.threads[slot].as_mut() {
                    sibling.stopped = signal;
                }
            }
        }
        notify_parent(state, current);
    })
}

/// Whether the running process is stopped.
pub fn current_stopped() -> bool {
    with_running(|thread| thread.stopped != 0 && !thread.zapped)
}

/// Run `f` on the running process's signal state.
pub fn with_signals<R>(f: impl FnOnce(&mut SignalState) -> R) -> R {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let result = f(&mut state.threads[current].as_mut().expect("current thread missing").signals);
        sync_group(state, current, false); // handlers are the process's
        result
    })
}

/// After `sigaction` set a handler to SIG_IGN (or SIG_DFL for a signal
/// ignored by default): drop that signal where it's pending in any thread
/// of the process, not just this one, as Linux does.
pub fn drop_ignored_signals() {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let tgid = state.threads[current].as_ref().map_or(0, |t| t.tgid);
        for slot in 0..state.top {
            if (slot == current || is_sibling(state, slot, tgid, current))
                && let Some(thread) = state.threads[slot].as_mut()
            {
                thread.signals.drop_ignored();
            }
        }
    })
}

/// A CPU fault in the running thread raises `signal` with `info` (its
/// address): it's made pending at once and comes first
/// (`signal::SYNCHRONOUS`). If the thread blocks or ignores it, it can't
/// be put off (the faulting instruction would only fault again), so, as
/// Linux's force_sig does, it's unblocked and its handler reset to the
/// default: the process dies of it.
pub fn force_fault_signal(signal: u8, info: SigInfo) {
    use crate::signal::{bit, SigAction, SIG_IGN};
    with_signals(|signals| {
        let action = &mut signals.actions[signal as usize - 1];
        if action.handler == SIG_IGN || signals.blocked & bit(signal) != 0 {
            *action = SigAction::default();
            signals.blocked &= !bit(signal);
        }
        signals.post(signal, info);
    });
}

/// Whether the running thread has a signal it should act on now.
pub fn signal_pending() -> bool {
    with_signals(|signals| signals.next_deliverable().is_some())
}

/// What `wait_child` found.
pub enum WaitResult {
    /// A child exited: its pid and status.
    Exited(Pid, u32),
    /// A child stopped (reported with WUNTRACED): its pid and the signal.
    Stopped(Pid, u8),
    /// A stopped child was continued (reported with WCONTINUED).
    Continued(Pid),
    /// Matching children exist but none has exited yet.
    NotYet,
    /// No child matches at all (NoChildren).
    NoChildren,
}

/// `wait4`'s search: `filter` > 0 waits for that pid, -1 for any child, 0
/// for any child in the caller's process group, < -1 for any child in
/// group -filter. Claims (removes) the exit record it returns. Also
/// reports a child that stopped if `stops`, and one that was continued if
/// `continues`, each once.
///
/// `which` says whether clone children (see `Thread::exit_signal`) count.
pub fn wait_child(filter: i64, which: WhichChildren, stops: bool, continues: bool) -> WaitResult {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let me = state.threads[current].as_ref().map(|t| t.tgid).filter(|&t| t != 0)
            .unwrap_or_else(|| pack_pid(current, state.slot_generations[current]));
        let my_pgid = state.threads[state.current()].as_ref().map_or(0, |t| t.pgid);
        let selected = |pid: Pid, pgid: Pid| match filter {
            -1 => true,
            0 => pgid == my_pgid,
            f if f > 0 => pid == f as Pid,
            f => pgid == (-f) as Pid,
        };
        let kind = |clone_child: bool| match which {
            WhichChildren::All => true,
            WhichChildren::Clone => clone_child,
            WhichChildren::Ordinary => !clone_child,
        };
        let matches = |pid: Pid, pgid: Pid, clone_child: bool| selected(pid, pgid) && kind(clone_child);
        for record in state.exited.iter_mut() {
            if let Some(r) = *record {
                if r.parent == me && matches(r.pid, r.pgid, r.clone_child) {
                    *record = None;
                    return WaitResult::Exited(r.pid, r.status);
                }
            }
        }
        let mut living = false;
        for slot in 0..state.top {
            let zombie = state.is_zombie(slot);
            let Some(t) = state.threads[slot].as_mut() else { continue };
            let pid = t.tgid; // the child process, whichever of its threads this is
            let clone_child = t.exit_signal != crate::signal::SIGCHLD;
            if t.parent != me || !matches(pid, t.pgid, clone_child) || zombie {
                continue;
            }
            living = true;
            if stops && t.stopped != 0 && t.stop_unreported {
                t.stop_unreported = false;
                return WaitResult::Stopped(pid, t.stopped);
            }
            if continues && t.continue_unreported {
                t.continue_unreported = false;
                return WaitResult::Continued(pid);
            }
        }
        if living { WaitResult::NotYet } else { WaitResult::NoChildren }
    })
}

/// Which children `wait_child` looks at (`wait4`'s __WCLONE and __WALL).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WhichChildren {
    /// Those whose exit signal is SIGCHLD: the default.
    Ordinary,
    /// Only the others (__WCLONE).
    Clone,
    /// Both (__WALL).
    All,
}

/// The running thread's kernel stack, as an address range: it has to be
/// mapped into any new address space the thread will run under (`execve`).
pub fn current_kernel_stack() -> core::ops::Range<u64> {
    with_current_thread(|thread| {
        let base = thread.stack_base as u64;
        base..base + thread.stack_size as u64
    })
}

/// Map the running thread's kernel stack into `mapper`'s address space, at
/// the same addresses (kernel-only), as `spawn_isolated_inner` does for a
/// new thread.
pub fn map_current_kernel_stack(
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> bool {
    let range = current_kernel_stack();
    let kernel_mapper = unsafe { memory::mapper_for(kernel_page_table(), memory::physical_memory_offset()) };
    let first_page = Page::<Size4KiB>::containing_address(VirtAddr::new(range.start));
    for i in 0..(range.end - range.start) / 4096 {
        let page = first_page + i;
        let Ok(frame) = kernel_mapper.translate_page(page) else { return false };
        let mapped = unsafe { mapper.map_to(page, frame, PageTableFlags::PRESENT | PageTableFlags::WRITABLE | crate::memory::no_execute(), frame_allocator) };
        match mapped {
            Ok(flush) => flush.ignore(),
            Err(_) => return false,
        }
    }
    true
}

/// `execve`'s switch: the running process now runs in `page_table`, with
/// fresh FS and GS bases, FPU state, heap/mmap bookkeeping and signal handlers.
/// Returns the old page table for the caller to free, unless another
/// process is still in it (its `vfork` parent, usually). CR3 is switched
/// here, with interrupts off so the thread's record and the live registers
/// change together.
///
/// The caller is the process's only thread by now. If it wasn't the first,
/// it moves into the first thread's slot (held for it by `zap_siblings`),
/// so its tid becomes the pid, as Linux's `de_thread` swaps them. Its
/// `clear_child_tid` is forgotten: the address meant something only to the
/// old program.
pub fn replace_current_image(page_table: PhysFrame, personality: &'static Personality, memory: UserMemory, gs_base: u64) -> Option<PhysFrame> {
    interrupts::without_interrupts(|| {
        take_leader_slot();
        let stack = current_kernel_stack();
        let old = with_current_thread(|thread| {
            let old = thread.page_table.replace(page_table);
            thread.fs_base = 0;
            thread.gs_base = gs_base;
            thread.fpu_state = FpuState::new();
            thread.personality = personality;
            set_running_personality(personality);
            thread.user_memory = memory;
            thread.signals = thread.signals.for_exec();
            thread.clear_child_tid = 0;
            thread.execed = true;
            old
        });
        FsBase::write(VirtAddr::new(0));
        set_gs_base(gs_base);
        FpuState::new().restore();
        unsafe { Cr3::write(page_table, Cr3::read().1) };
        this_core::block().table.store(page_table.start_address().as_u64(), Ordering::Relaxed);
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        vfork_done(state);
        let old = old?;
        if state.threads[..state.top].iter().flatten().any(|thread| thread.page_table == Some(old)) {
            // Only this thread's kernel stack comes out of it, as for a
            // thread that ends (see `reap_zombie`).
            memory::unmap_borrowed(old, stack, memory::physical_memory_offset());
            return None;
        }
        Some(old)
    })
}

/// `replace_current_image`'s move of the running thread into its
/// process's first slot, if it isn't there. Interrupts are off (the
/// caller's), so nothing runs while the thread changes slot; it's running,
/// so it's in no queue, and nothing else of its process is left.
fn take_leader_slot() {
    let mut guard = SCHEDULER.lock();
    let state = guard.as_mut().expect("scheduler not initialized");
    let current = state.current();
    let Some(tgid) = state.threads[current].as_ref().map(|t| t.tgid) else { return };
    let (leader, generation) = unpack_pid(tgid);
    if tgid == 0 || leader == current || leader >= MAX_THREADS {
        return;
    }
    if state.held[leader] == tgid {
        state.held[leader] = 0;
    }
    // Empty and not reused since that thread had it (the hold sees to
    // that while the other threads go; with none, the first thread ended
    // earlier and nobody has taken the slot since).
    let free = state.threads[leader].is_none()
        && !state.is_zombie(leader)
        && state.held[leader] == 0
        && state.slot_generations[leader] == generation;
    if !free {
        return; // it keeps its own tid
    }
    if let Some(thread) = state.threads[current].take() {
        fill_slot(state, leader, thread);
    }
    trim_top(state);
    state.this_core().current = leader;
}

/// Start a copy of the running process (`fork`): a new thread running in
/// `page_table` (already a copy of the caller's memory, with its kernel
/// stack mapped by `spawn_isolated_inner`), with copies of the caller's
/// descriptors, directory, signal handlers and FS base, which returns to
/// ring 3 with `frame`'s registers, and with FS base `tls` if given
/// (`clone`'s CLONE_SETTLS) or else the caller's. Returns the child's pid,
/// or `None` if the thread table is full. `vfork`: its parent is going to
/// wait for it (see `Thread::vfork`), and `page_table` may be the caller's
/// own.
///
/// Interrupts stay off from creating the child until it's fully set up:
/// it's runnable from the moment it exists, and running it any earlier
/// would find no registers to return with.
pub fn fork_current(
    frame: [u64; FORK_FRAME_WORDS],
    page_table: PhysFrame,
    tls: Option<u64>,
    child: ForkChild,
    vfork: bool,
    kernel_mapper: &mut OffsetPageTable,
    child_mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<Pid> {
    interrupts::without_interrupts(|| {
        if current_zapped() {
            return None; // the process is ending: no new children for it
        }
        let options = child;
        let child = spawn_isolated_inner(fork_trampoline, None, page_table, current_personality(), kernel_mapper, child_mapper, frame_allocator)?;
        let parent = current_tgid();
        let fs_base = tls.unwrap_or_else(|| FsBase::read().as_u64());
        let (caller_page_table, flags) = Cr3::read();
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        unsafe { Cr3::write(state.kernel_page_table, flags) };
        let current = state.current();
        let (child_slot, _) = unpack_pid(child);
        let (credentials, affinity) = state.threads[current].as_ref().map(|me| (me.credentials, me.affinity)).expect("current thread missing");
        let (files, (cwd, root, exe, dumpable), umask, user_memory, pgid, sid, signals, identity, grandparent, own_exit_signal) = {
            let me = state.threads[current].as_mut().expect("current thread missing");
            let files = files_of(me).lock().copy();
            (Some(Arc::new(spin::Mutex::new(files))), (me.cwd.clone(), me.root.clone(), me.exe.clone(), me.dumpable), me.umask, me.user_memory, me.pgid, me.sid, me.signals.for_fork(), me.identity, me.parent, me.exit_signal)
        };
        let thread = state.threads[child_slot].as_mut().expect("fork child missing");
        thread.open_files = files; // the console defaults it was given are dropped here
        thread.cwd = cwd;
        thread.exe = exe;
        thread.root = root;
        thread.dumpable = dumpable;
        thread.umask = umask;
        thread.credentials = credentials;
        thread.user_memory = user_memory;
        // CLONE_PARENT: a sibling of the caller, which ends with the
        // caller's own exit signal, as on Linux.
        (thread.parent, thread.exit_signal) =
            if options.same_parent { (grandparent, own_exit_signal) } else { (parent, options.exit_signal) };
        thread.execed = false;
        thread.clear_child_tid = options.clear_child_tid;
        thread.set_child_tid = options.set_child_tid;
        thread.vfork = vfork;
        thread.pgid = pgid;
        thread.sid = sid;
        thread.signals = signals;
        thread.identity = identity;
        thread.fs_base = fs_base;
        thread.gs_base = GsBase::read().as_u64();
        thread.fpu_state.save(); // the caller's live SSE registers
        thread.fork_frame = Some(frame);
        thread.affinity = affinity;
        state.find_core(child_slot);
        unsafe { Cr3::write(caller_page_table, flags) };
        Some(child)
    })
}

/// What `fork_current` is told about the child beyond its registers
/// (`clone`'s flags).
#[derive(Clone, Copy)]
pub struct ForkChild {
    /// The signal its parent gets when it ends (0 for none).
    pub exit_signal: u8,
    /// CLONE_PARENT: its parent is the caller's parent.
    pub same_parent: bool,
    /// CLONE_CHILD_CLEARTID: cleared and woken when it exits.
    pub clear_child_tid: u64,
    /// CLONE_CHILD_SETTID: where it writes its pid, in its own memory.
    pub set_child_tid: u64,
}

/// Where a `fork` child starts: back to ring 3 with its parent's
/// registers, as if returning from the same syscall (with 0 in RAX).
/// First, in its own memory, it writes its pid where CLONE_CHILD_SETTID
/// said to, as Linux's `schedule_tail` does.
fn fork_trampoline() -> ! {
    let (frame, set_child_tid, pid) = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let current = state.current();
        let pid = pack_pid(current, state.slot_generations[current]);
        let thread = state.threads[current].as_mut().expect("fork_trampoline: no thread");
        let frame = thread.fork_frame.take().expect("fork_trampoline entered for a thread with no fork frame");
        (frame, core::mem::take(&mut thread.set_child_tid), pid)
    });
    if set_child_tid != 0 && crate::user_copy::user_range_ok(set_child_tid, 4, true) {
        crate::user_copy::copy_to_user(set_child_tid, &(pid as u32).to_le_bytes());
    }
    crate::process::wait_while_stopped(); // or suspended, as it can be from the start
    crate::entry::return_to_user(&frame)
}

/// What a new thread of a process starts with.
pub struct NewThread {
    pub frame: [u64; FORK_FRAME_WORDS],
    /// Where FS and GS point; the same as the caller's if not given.
    pub fs_base: Option<u64>,
    pub gs_base: Option<u64>,
    /// Where to write 0 and futex-wake when it exits, or 0.
    pub clear_child_tid: u64,
    /// Its floating-point registers and settings are as in a new process, not
    /// the caller's.
    pub clean_fpu: bool,
    /// It waits until it's resumed (`suspend`).
    pub suspended: bool,
    pub waitable: Option<Arc<Waitable>>,
}

/// Start a new thread of the running process (`clone` with CLONE_THREAD):
/// it runs in the same address space, sharing everything a process's
/// threads share, returns to ring 3 with `new.frame`'s registers (its own
/// stack pointer among them), and has the caller's signal mask. Returns its
/// thread id, or `None` if the thread table is full.
pub fn spawn_thread(
    new: NewThread,
    kernel_mapper: &mut OffsetPageTable,
    mapper: &mut OffsetPageTable,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Option<Pid> {
    interrupts::without_interrupts(|| {
        if current_zapped() {
            return None; // the process is ending, or another thread is in execve
        }
        let page_table = current_page_table();
        let child = spawn_isolated_inner(fork_trampoline, None, page_table, current_personality(), kernel_mapper, mapper, frame_allocator)?;
        let fs_base = new.fs_base.unwrap_or_else(|| FsBase::read().as_u64());
        let (caller_page_table, flags) = Cr3::read();
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        unsafe { Cr3::write(state.kernel_page_table, flags) };
        let current = state.current();
        let (child_slot, _) = unpack_pid(child);
        let me = state.threads[current].as_mut().expect("current thread missing");
        let files = Some(files_of(me).clone()); // the same table
        let (credentials, affinity) = (me.credentials, me.affinity);
        let (files, (cwd, root, exe, dumpable), umask, user_memory, parent, pgid, sid, identity, tgid, execed, exit_signal) =
            (files, (me.cwd.clone(), me.root.clone(), me.exe.clone(), me.dumpable), me.umask, me.user_memory, me.parent, me.pgid, me.sid, me.identity, me.tgid, me.execed, me.exit_signal);
        let signals = me.signals.for_thread();
        let regions = me.regions.clone(); // the same ones
        let thread = state.threads[child_slot].as_mut().expect("new thread missing");
        thread.open_files = files;
        thread.cwd = cwd;
        thread.regions = regions;
        thread.exe = exe;
        thread.root = root;
        thread.dumpable = dumpable;
        thread.umask = umask;
        thread.credentials = credentials;
        thread.user_memory = user_memory;
        thread.parent = parent;
        thread.pgid = pgid;
        thread.sid = sid;
        thread.identity = identity;
        thread.tgid = tgid;
        thread.execed = execed;
        thread.exit_signal = exit_signal; // the process's, whichever thread ends it last
        thread.signals = signals;
        thread.clear_child_tid = new.clear_child_tid;
        thread.fs_base = fs_base;
        thread.gs_base = new.gs_base.unwrap_or_else(|| GsBase::read().as_u64());
        if !new.clean_fpu {
            thread.fpu_state.save();
        }
        thread.suspended = new.suspended as u32;
        thread.waitable = new.waitable;
        thread.fork_frame = Some(new.frame);
        thread.affinity = affinity;
        state.find_core(child_slot);
        unsafe { Cr3::write(caller_page_table, flags) };
        Some(child)
    })
}

/// Give a process started by Velora's own `spawn` its parent (so `wait4`
/// can collect it, if the parent is a Linux program) and its own process
/// group, which becomes the terminal's foreground group.
pub fn set_spawned_parent(child: Pid, parent: Pid) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return };
        if let Some(slot) = slot_of(state, child) {
            if let Some(thread) = state.threads[slot].as_mut() {
                thread.parent = parent;
            }
        }
    })
}

/// Load `base` as the GS base. Nearly every thread's is 0, so usually there's
/// nothing to write, which takes longer than finding that out.
fn set_gs_base(base: u64) {
    if GsBase::read().as_u64() != base {
        GsBase::write(VirtAddr::new_truncate(base));
    }
}

/// Set the GS base a not-yet-run process will start with.
pub fn set_gs_base_of(pid: Pid, base: u64) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return };
        if let Some(slot) = slot_of(state, pid)
            && let Some(thread) = state.threads[slot].as_mut()
        {
            thread.gs_base = base;
        }
    })
}

/// Set the FS base a not-yet-run process will start with (`clone` with
/// CLONE_SETTLS).
pub fn set_fs_base_of(pid: Pid, base: u64) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let Some(state) = guard.as_mut() else { return };
        if let Some(slot) = slot_of(state, pid) {
            if let Some(thread) = state.threads[slot].as_mut() {
                thread.fs_base = base;
            }
        }
    })
}

/// Give the running process a new identity (`execve`, Velora's spawn).
pub fn set_current_identity(identity: Identity) {
    with_process(|thread| thread.identity = identity);
}

/// Set process `pid`'s identity.
pub fn set_identity_of(pid: Pid, identity: Identity) {
    interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        if let Some(slot) = slot_of(state, pid) {
            if let Some(thread) = state.threads[slot].as_mut() {
                thread.identity = identity;
            }
        }
    });
}

/// Say which file process `pid`'s program came from. Under the kernel's page
/// table.
pub fn set_exe_of(pid: Pid, path: String) {
    let old = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let thread = state.threads[slot_of(state, pid)?].as_mut()?;
        Some(core::mem::replace(&mut thread.exe, path))
    });
    drop(old);
}

/// Say which addresses process `pid`'s new program has taken. Under the
/// kernel's page table.
pub fn set_regions_of(pid: Pid, regions: Option<Regions>) {
    let regions = regions.map(|regions| Arc::new(spin::Mutex::new(regions)));
    let old = interrupts::without_interrupts(|| {
        let mut guard = SCHEDULER.lock();
        let state = guard.as_mut().expect("scheduler not initialized");
        let thread = state.threads[slot_of(state, pid)?].as_mut()?;
        Some(core::mem::replace(&mut thread.regions, regions))
    });
    drop(old);
}

/// The running process's regions. Under the kernel's page table, and to be
/// dropped under it.
pub fn current_regions() -> Option<Arc<spin::Mutex<Regions>>> {
    with_current_thread(|thread| thread.regions.clone())
}

/// Which file the running program came from. Under the kernel's page table.
pub fn current_exe() -> String {
    with_process(|thread| thread.exe.clone())
}

/// Rename the running process (`prctl(PR_SET_NAME)`).
pub fn set_current_name(name: &[u8]) {
    with_process(|thread| thread.identity.set_name(name));
}

/// The running process's name.
pub fn current_name() -> [u8; 16] {
    with_current_thread(|thread| thread.identity.name)
}

/// What `/proc` shows about one process.
pub struct ProcessInfo {
    pub pid: Pid,
    pub parent: Pid,
    pub pgid: Pid,
    pub sid: Pid,
    pub identity: Identity,
    pub credentials: Credentials,
    /// 'R' (running or ready) or 'S' (waiting).
    pub state: u8,
    pub cpu_nanos: u64,
    pub started_nanos: u64,
    /// Its own address space, or `None` for a kernel thread.
    pub page_table: Option<PhysFrame>,
    pub user_memory: UserMemory,
    pub cwd: String,
    pub exe: String,
    /// How many threads it has.
    pub threads: usize,
}

/// Every process and kernel thread, lowest slot first, except the boot
/// thread: it's the idle loop (like Linux's pid 0, which isn't listed
/// either). Allocates: call under the kernel's page table.
pub fn processes() -> Vec<ProcessInfo> {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        let mut out = Vec::new();
        for (slot, thread) in state.threads[..state.top].iter().enumerate() {
            let Some(thread) = thread else { continue };
            if thread.idle || state.is_zombie(slot) {
                continue;
            }
            let mut cycles = thread.cpu_cycles;
            let running = state.core_of(slot);
            if let Some(core) = running {
                cycles += now.saturating_sub(state.cores[core].switched_in);
            }
            // A process's other threads add to its entry.
            let pid = if thread.tgid != 0 { thread.tgid } else { pack_pid(slot, state.slot_generations[slot]) };
            if let Some(entry) = out.iter_mut().find(|p: &&mut ProcessInfo| p.pid == pid) {
                entry.threads += 1;
                entry.cpu_nanos += crate::time::cycles_to_nanos(cycles);
                if thread.stopped == 0 && !(thread.waiting && running.is_none()) && entry.state == b'S' {
                    entry.state = b'R';
                }
                continue;
            }
            out.push(ProcessInfo {
                threads: 1,
                pid,
                parent: thread.parent,
                pgid: thread.pgid,
                sid: thread.sid,
                identity: thread.identity,
                credentials: thread.credentials,
                state: if thread.stopped != 0 {
                    b'T'
                } else if thread.waiting && running.is_none() {
                    b'S'
                } else {
                    b'R'
                },
                cpu_nanos: crate::time::cycles_to_nanos(cycles),
                started_nanos: thread.started_nanos,
                page_table: thread.page_table,
                user_memory: thread.user_memory,
                cwd: thread.cwd.clone(),
                exe: thread.exe.clone(),
            });
        }
        out
    })
}

/// When thread `pid` of the running process started, and how long it has run,
/// in nanoseconds, or None if it has ended. With a pid of 0 it's for the
/// process: since its first thread started, and all its threads together,
/// without those that have ended.
pub fn times_of(pid: Pid) -> Option<(u64, u64)> {
    let tgid = current_tgid();
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref()?;
        let now = unsafe { core::arch::x86_64::_rdtsc() };
        let mut found: Option<(u64, u64)> = None;
        for slot in (0..state.top).filter(|&slot| is_sibling(state, slot, tgid, NO_THREAD)) {
            if pid != 0 && pack_pid(slot, state.slot_generations[slot]) != pid {
                continue;
            }
            let Some(thread) = state.threads[slot].as_ref() else { continue };
            let since = state.core_of(slot).map_or(0, |core| now.saturating_sub(state.cores[core].switched_in));
            let (started, ran) = found.unwrap_or((u64::MAX, 0));
            found = Some((started.min(thread.started_nanos), ran + thread.cpu_cycles + since));
        }
        found.map(|(started, cycles)| (started, crate::time::cycles_to_nanos(cycles)))
    })
}

/// How many pages process `pid` has mapped now: none if it's gone, or is a
/// kernel thread.
pub fn mapped_pages(pid: Pid) -> u64 {
    // All of it with interrupts off: a process that isn't running can't end,
    // and one that has isn't found.
    interrupts::without_interrupts(|| {
        let table = {
            let guard = SCHEDULER.lock();
            let state = guard.as_ref().expect("scheduler not initialized");
            state.threads[..state.top].iter().enumerate().find_map(|(slot, thread)| {
                let thread = thread.as_ref().filter(|_| !state.is_zombie(slot))?;
                let own = if thread.tgid != 0 { thread.tgid } else { pack_pid(slot, state.slot_generations[slot]) };
                thread.page_table.filter(|_| own == pid)
            })
        };
        table.map_or(0, memory::count_user_pages)
    })
}

/// (thread switches since boot, threads ever created), for `/proc/stat`.
pub fn counters() -> (u64, u64) {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        let state = guard.as_ref().expect("scheduler not initialized");
        (state.switches, state.slot_generations.iter().sum())
    })
}

/// Each core's time since boot in nanoseconds: its number, and what user
/// processes, kernel threads and nothing at all had of it.
pub fn cpu_times() -> impl Iterator<Item = (usize, [u64; 3])> {
    this_core::numbers(this_core::used()).map(|number| {
        let cycles = interrupts::without_interrupts(|| {
            let guard = SCHEDULER.lock();
            let state = guard.as_ref().expect("scheduler not initialized");
            let core = &state.cores[number];
            let mut totals = core.totals;
            let now = unsafe { core::arch::x86_64::_rdtsc() };
            totals[time_kind(state, core.current)] += now.saturating_sub(core.switched_in);
            totals
        });
        (number, cycles.map(crate::time::cycles_to_nanos))
    })
}

/// The 1, 5 and 15 minute load averages, fixed point with 11 fraction
/// bits.
pub fn load_averages() -> [u64; 3] {
    interrupts::without_interrupts(|| {
        let guard = SCHEDULER.lock();
        guard.as_ref().expect("scheduler not initialized").loads
    })
}

