# The processor's other cores

Branch `feat/cores`, from `main` (without `feat/usb-hubs` and `feat/usb-write`, which wait for another stick to try).

**So far (step 1):** Velora finds the processor's cores and wakes them. They then wait: **every program still runs on the first one**, so nothing is faster yet. The command `cores` lists them. **Not tried on a real PC yet.**

## How a core is woken (`src/cores.rs`)

1. The firmware's ACPI tables list the cores (`acpi::processors`). Those that are switched off there are left alone.
2. The first core sends each a message through its interrupt controller, the APIC: reset, then, 10 ms later, "start at this page". If there's no answer it's said once more.
3. The core starts in 16-bit mode, below 1 MiB, in a page that `core_start` was copied to. It goes straight to 64-bit mode, to the kernel's page tables and to a stack of its own.
4. It loads its own segment table and TSS, the shared interrupt table, and the first core's settings, says that it's there, and sleeps with interrupts off.

They're woken one at a time. One that doesn't answer in about 200 ms is reset again, so it can't turn up later on another's stack, and Velora goes on without it.

**The low page:** started by a BIOS, it's where the loader's own code was. Started by UEFI, it's the page the loader jumped into the kernel from, which it now passes on (`handoff.rs`, version 3: a loader and kernel from different builds don't fit together, but they're always built as one).

`/proc/cpuinfo` and `sched_getaffinity` still say one, since that's how many run programs.

## Tried

- QEMU: 1, 3 and 4 cores with a BIOS, 1 and 8 with UEFI from the stick image, with and without KVM.
- VirtualBox: 4 cores.
- Every test program, on a VM with 4 cores.
- A core in the list that isn't there, and the APIC in its newer mode (x2APIC), each forced with a changed kernel: the first is said and passed over, the second works.

## What's next

The kernel takes "no interrupts" to mean that nothing else is running. That's in over 20 files, and it's only true on one core. So, in this order:

2. **What each core has for itself:** the thread it's running, its kernel stack for `syscall` (now `SYSCALL_KERNEL_RSP` and `USER_RSP_SCRATCH`, one of each), and its own timer interrupt, from its APIC. Programs still on one core.
3. **One lock for the whole kernel:** a core takes it on entering the kernel and gives it back on leaving. What's written for one core stays right, and programs run at once on all of them. It's how Linux began, too.
4. **Telling the others when a page is taken away** ("TLB shootdown"): each core remembers page tables' entries, and would go on using memory that's no longer the program's.
5. **Smaller locks** where measuring shows that cores wait for each other.

Programs get faster with step 3, those that calculate most of all.
