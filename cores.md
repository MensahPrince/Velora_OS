# The processor's other cores

Branch `feat/cores`, from `main` (without `feat/usb-hubs` and `feat/usb-write`, which wait for another stick to try).

**So far (steps 1 to 4):** programs run on all of the processor's cores at once, up to 64. The kernel itself runs on one core at a time. The command `cores` lists the cores and how long each has been busy. **It works on the HP** (8 cores, 2026-12-24); not tried on the ThinkPad yet.

## How a core is woken (`src/cores.rs`)

1. The firmware's ACPI tables list the cores (`acpi::processors`). Those that are switched off there are left alone.
2. The first core sends each a message through its interrupt controller, the APIC: reset, then, 10 ms later, "start at this page". If there's no answer it's said once more.
3. The core starts in 16-bit mode, below 1 MiB, in a page that `core_start` was copied to. It goes straight to 64-bit mode, to the kernel's page tables and to a stack of its own.
4. It loads its own segment table and TSS, the shared interrupt table, and the first core's settings, says that it's there, and sleeps until Velora has started. Its own timer interrupts it 250 times a second.
5. Its clock is compared with the first core's a hundred times. Then, once Velora has started, all of them take part.

They're woken one at a time. One that doesn't answer in about 200 ms is reset again, so it can't turn up later on another's stack, and Velora goes on without it. The same goes for one whose clock differs or whose timer doesn't come, and for those past the 64th. `cores` says which and why.

**The low page:** started by a BIOS, it's where the loader's own code was. Started by UEFI, it's the page the loader jumped into the kernel from, which it now passes on (`handoff.rs`, version 3: a loader and kernel from different builds don't fit together, but they're always built as one).

## The kernel's lock (`src/kernel_lock.rs`)

The kernel took "no interrupts" to mean that nothing else is running, in over 20 files. One lock keeps that true: **a core has it exactly while it runs the kernel's code.**

- It takes it on every way in (system calls, faults, interrupts) and gives it back on every way out to a program, or when it has nothing to do.
- It's the core's, not the thread's, and stays taken while changing threads. So a thread is off its stack before another core can take it.
- In a long system call, others get their turn at each timer interrupt.
- Whoever is there first gets it, but a core that gives it back lets those who wait go before it. Strictly in the order they came was tried: with more virtual cores than real ones it took twice as long, since it was often the turn of one that wasn't running.

## Threads on several cores (`src/scheduler/mod.rs`)

- **One queue for all.** A core that's free takes the next thread. One that has nothing to do halts, and is called when there's something.
- **Each core has a thread for doing nothing.** They're outside the thread table, so they don't take room from programs, and `ps` doesn't show them. The keyboard's work, which the first one did before, has a thread of its own.
- **Programs can choose** their cores: `sched_setaffinity`, `sched_getaffinity` and `getcpu` are real now. `/proc/cpuinfo` and `/proc/stat` show every core.
- **A signal** for a thread that's busy on another core calls that core, so it comes at once.

## Memory that others are using

- **Taking pages away:** a core remembers what it looked up in the page tables. Before a page is used for something else, protected, or shared with a child, the cores that run the same program are called into the kernel, and forget it all before they go on.
- **Two threads at the same new page:** the second finds that it's all done, and goes on. What to do goes by what's there now, not by what the processor saw before it waited for the lock.
- **`mmap` over something that's there** isn't one step: a thread that finds nothing there meanwhile waits for it.
- **`membarrier`** did nothing with one core, and calls the others now.

## What each core has for itself (`src/this_core.rs`)

- **Its number.** Each core's TSS is at a place of its own in its segment table, and the `str` instruction tells which. That works anywhere, interrupts too, and leaves the GS register to Windows programs.
- **The stack for system calls,** and a place for the program's own while changing to it. `syscall` leaves no register free, so its entry finds them by GS (`swapgs`), and gives GS back before interrupts are on again.
- **The thread it's running,** the one that has just ended there and is still to be freed, when it changed threads, and where its time went (`OnCore` in the scheduler).
- **Its page tables,** and whether it has the kernel's lock, runs a program or has nothing to do (`Block`).
- **A timer,** in its own APIC, measured against the clock when starting. The first core keeps the PC's old timer, which also does what's needed once for all of them.
- **Its tables aren't on the kernel's heap,** which a program's page tables don't have: the processor reads them at any time. (Having them there reset the PC at the first program.)

**What it costs:** 55 to 75 processor cycles for each system call (`getuid` 694 before and 749 now, `getppid` 1743 and 1818, on an i5-7200U under KVM). About 30 of them are the two `swapgs`. The first tries cost far more: looking through all the cores for each thread made `getuid` four times slower, and `lsl`, which can also tell the number, takes 25 cycles where `str` takes 7.

The lock adds about 65 cycles more (`getuid` 763 with step 2 and 832 now, one after the other on the same day). Starting programs, pipes and files took as long as before.

**What it brings:** four threads that calculate do 3.6 to 3.9 times the work of one, on that laptop's two cores of two threads each, as counted in a VM (3.35 times on Linux, without one).

## Tried

- **The HP laptop** (2026-12-24), from the stick: all 8 cores wake (APICs 0, 1, 8, 9, 16, 18, 20 and 22, which look like two kinds of core), and `coretest` passes, run once. Eight threads do 7.68 times the work of one, and a signal to another core takes 5 µs. That sum mostly waits for its own last result, so other programs may gain less.
- **`coretest`** checks all of this: 30 checks, on Linux first. With the calls to the other cores left out it fails at once, so it does notice.
- QEMU: 1, 2 and 4 cores with a BIOS, 16 with UEFI from the stick image, with KVM, and 4 without.
- VirtualBox: 4 cores, all of `coretest`.
- Every test program and the Windows ones with several cores. Then ten rounds of `coretest` and a Go program while nine others ran.
- A core in the list that isn't there, x2APIC, and a panic while the other cores are busy, each with a changed kernel.

## What's next

- **The ThinkPad,** and longer use on the HP.
- **Smaller locks** (step 5), where measuring shows that cores wait for each other. Programs that calculate have all the cores, but those that mostly ask the kernel for things, or read files, still wait for one another there. The time a core waits counts as busy.
- Threads go to any core that's free. Staying on the same one would keep what it has in its cache.
