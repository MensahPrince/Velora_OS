# Memory audit 1

The first audit's memory reviewer compared Velora's handling of user memory with Linux's (`mm/mmap.c`, `mm/vma.c`, `mm/mprotect.c`, `mm/msync.c`, `mm/memory.c`). It made 9 findings. The worst, a program mapping over the kernel heap and panicking the kernel on its next `fork`, was fixed with the crashes (`crashes_audit_1.md`, item 1). The ELF reviewer added one more: the stack was a fixed 64 KiB. This file covers the other eight and the stack, all fixed on branch `fix/memory`.

## How it was checked

`disk/vmtest.c` has 45 checks in seven parts. `vmtest NAME` runs one part.

- **On Linux:** all 45 pass on this Linux machine.
- **On the old kernel:** every part fails. The `stack` part dies of SIGSEGV after its first check.
- **On the fixed kernel:** all 45 pass, and so do the other test programs: signaltest, polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie and hello. `cargo test` passes too.
- **In the shell:** Ctrl+C, Ctrl+Z, `fg`, background jobs and `wait` all still work in BusyBox's shell.

## The page table is the record of what's mapped

Before, the kernel tracked `mmap` with one pointer that only moved up. Linux keeps a list of mappings (VMAs). Velora now uses the page table itself, with one new kind of entry for pages that belong to a mapping but have no memory behind them (finding 6). Three helpers in `src/memory.rs` work on any range:

- `walk_range` visits only the entries in use, skipping page tables that aren't there. It takes time for what's mapped, not for the length, so `munmap` of the whole user half is quick.
- `find_free_range` finds the lowest free range. It checks the program's page table and the kernel's own tables.
- `prune_empty_tables` frees page tables that have nothing left in them.

## 2. `munmap` freed no page tables, and `mmap` never reused addresses

- **Before:** `mmap` handed out addresses upward and never reused them. `munmap` freed the pages but not the page tables under them. A loop of `mmap` and `munmap` across fresh 2 MiB regions kept one 4 KiB table per region until the process exited.
- **Now:**
  - `mmap` takes the lowest free range of its region (`find_free_range`), so a range `munmap` freed is handed out again.
  - `munmap` frees the tables it leaves empty, deepest first, as Linux's `free_pgtables` does. A table is freed only where the kernel's own page tables have none (`kernel_has_table`): under L4 entry 0, a process's tables are private copies pointing into the kernel's.
  - The check maps and unmaps one page in each of 2000 fresh 2 MiB regions, three times over, and reports the smallest drop in free memory. Now that's 0. (On the old kernel it was 16 MiB, but that counts the pages too, since `munmap` there refused these addresses.)
- **Threads:** with no cursor to bump, two threads mapping at once could have been handed the same free range. So each thread first claims its range (`scheduler::claim_mmap`): the search skips ranges other threads sharing the address space have claimed, and the claim is dropped when `mmap` returns (`MmapClaim`).

## 3. `brk` couldn't grow again after it shrank

- **Before:** shrinking kept the pages mapped but moved the end down. Growing again tried to map pages that were still there and failed.
- **Now:** shrinking unmaps the pages given back, as Linux does, so growing again maps fresh zeroed ones.

## 4. `munmap` worked only inside the mmap region

- **Before:** anything outside `[MMAP_BASE, end of what mmap handed out)` was EINVAL, so a mapping placed by a hint or by MAP_FIXED elsewhere could never be freed.
- **Now:** any range of the user half works, as on Linux, and a range with nothing mapped is 0. `memory::unmap_user_pages` frees only the program's own pages. A thread's kernel stack, which is mapped into its address space without the user bit, stays. A check unmaps the whole user half in a child: the child dies of SIGSEGV and the kernel carries on.

## 5. MAP_FIXED_NOREPLACE and MAP_SHARED_VALIDATE

- **Before:** MAP_FIXED_NOREPLACE was treated as a hint, which inside the mmap region was ignored. MAP_SHARED_VALIDATE checked nothing.
- **Now:**
  - MAP_FIXED_NOREPLACE maps exactly at the address if nothing is there (claimed like any other mapping), returns EEXIST if something is, and EINVAL if the address is unaligned.
  - MAP_SHARED_VALIDATE on a file refuses any flag outside Linux's `LEGACY_MAP_MASK` with EOPNOTSUPP. That includes MAP_SYNC, MAP_FIXED_NOREPLACE and unknown bits. Plain MAP_SHARED still ignores unknown flags.
  - An address hint is now taken wherever nothing is mapped, inside the mmap region too, as on Linux, except over the stack's reserved region.

## 6. File pages past the end of the file

- **Before:** they were left unmapped. Touching one was SIGSEGV instead of SIGBUS, `mprotect` over the whole mapping failed with ENOMEM, and the next `mmap` could land in the hole.
- **Now:** each gets a `memory::PAST_END` marker. This is a page-table entry with the present bit clear (the CPU ignores every other bit of those) and a spare bit set.
  - The x86_64 crate's mapper treats any nonzero entry as in use, so nothing else is mapped over a marker.
  - `mprotect` and `munmap` over the mapping include the markers.
  - `fork` copies them.
  - A fault on one is SIGBUS with BUS_ADRERR, as on Linux.

## 7. `mmap` didn't check the offset of anonymous mappings

- **Now:** an unaligned offset is EINVAL whatever the mapping, checked first, as in Linux's `sys_mmap`.

## 8. PROT_GROWSDOWN and PROT_GROWSUP

- **Before:** `mprotect` refused both with EINVAL.
- **Now:**
  - PROT_GROWSDOWN on the stack applies the change from the bottom of the stack's reserved region up to the end of the range, skipping pages it hasn't grown into yet. Linux applies it from the start of the stack's VMA in the same way.
  - Anywhere else, PROT_GROWSDOWN is EINVAL, as on Linux for memory that doesn't grow down.
  - PROT_GROWSUP is always EINVAL: nothing on x86-64 grows up.

## 9. `msync` over unmapped memory returned 0

- **Now:** it writes back whatever is mapped in the range, then returns ENOMEM if any page in it wasn't, as Linux does (`memory::all_programs_pages`).

## The stack grows (from the ELF review)

- **Before:** the stack was a fixed 64 KiB, with the arguments and environment taken out of it. A 100 KB local array or deep recursion died of SIGSEGV.
- **Now:**
  - `elf::load` maps 128 KiB at first, as Linux's `setup_arg_pages` does.
  - Below that, `memory::populate_stack_page` maps a zeroed page wherever the stack is touched. It's called from the page-fault handler, and from `user_range_mapped` when a syscall is given a buffer there, which Linux also allows.
  - Each new page has the protection of the nearest stack page above it, as a page of Linux's stack VMA would.
  - The limit is 8 MiB below the top (`elf::STACK_LIMIT`), Linux's default soft limit. `getrlimit(RLIMIT_STACK)` now reports it instead of "unlimited". Past it, the program dies of SIGSEGV.
  - Pages between those touched stay unmapped until used, so a 2 MiB array touched only at its two ends costs two pages.

## Not covered

- A mapping in the stack's reserved region stops the stack growing past it. Linux also keeps a 1 MiB gap below the stack free (`stack_guard_gap`); Velora keeps no gap.
- A file that grows after it's mapped doesn't fill in its `PAST_END` pages: they stay SIGBUS. Linux maps the new data.
- `setrlimit` is accepted but changes nothing, the stack's limit included.
- `mmap` without a hint takes the lowest free range of its region, where Linux takes the highest below the stack. Programs can't tell, but addresses differ from Linux's.
- `user_pages_replaceable` (MAP_FIXED) and `protect_user_pages` (`mprotect`) still work page by page, so a MAP_FIXED or `mprotect` call over many gigabytes is slow. `munmap`, `msync` and the search for free space aren't.
