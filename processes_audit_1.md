# Processes audit 1

The first audit's threads reviewer compared Velora's processes and threads with Linux's (`fs/exec.c`, `kernel/fork.c`, `kernel/exit.c`, `kernel/sys.c`, `kernel/futex/`). It found no memory-safety bug, and made 9 findings about behaviour that differs from Linux. Two of them were fixed in earlier rounds:

- Children were never reaped at once when SIGCHLD is ignored (`signals_audit_1.md`, item 4).
- `clone` without CLONE_VM ignored the stack it was given (`crashes_audit_1.md`, list item 1).

This file covers the other seven, all fixed on branch `fix/processes`. The numbers are the reviewer's. Testing item 1 also turned up a kernel crash the audit missed, described first below.

## How it was checked

`disk/proctest.c` has 41 checks in seven parts, and `proctest NAME` runs one part. Run it by its full path (`/proctest`), because it runs itself again and runs `disk/bare.c` from the same directory. `bare` is a program with no C library, built with `-nostdlib` (`build.rs`'s `BARE_PROGRAMS`). A C library calls `set_tid_address` as it starts, which would hide what `execve` left in `clear_child_tid`.

- **On Linux:** all 41 pass on this machine, run 45 times, 5 of them on one CPU.
- **On the old kernel:** 34 fail, and the `futex` part hangs.
- **On the fixed kernel:** all 41 pass. So do the other test programs: signaltest, polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie, hello, vmtest and fstest. `cargo test` passes too.
- **In the shell:** background jobs, `wait`, `kill -STOP` and `-CONT`, pipelines, `setsid` and Ctrl+C all still work in BusyBox's shell, and `$PPID` is now 1 where it was 0. Ctrl+Z pressed through QEMU's monitor doesn't stop a job. It doesn't on the old kernel either, so it's left for the terminal round.

## A kernel crash: a thread's kernel stack freed as a page

- **Trigger:** `proctest execrace` (two threads calling `execve` at once) run 20 to 45 times in a row, on the old kernel or the new. The kernel then jumped to address 0 in ring 0 and panicked (a page fault, error code 0x10).
- **Cause** (`scheduler::reap_zombie`): when a thread that had exited was freed, its slot in the thread table was emptied under the scheduler's lock. Its kernel stack was unmapped from the address space its process's other threads still use only afterwards, with the lock dropped. If the timer switched to the thread running `execve` in that gap, it found no other threads left and freed the old address space. The dead thread's kernel stack was still mapped there, so its frames, which are kernel heap memory, went to the frame allocator as well. The next thread given that heap block as its kernel stack then had a page of it handed out and zeroed under it, and returned through the zeroed frames to address 0.
- **Fix:** `reap_zombie` unmaps the stack inside the locked section that empties the slot. That touches only page tables, through the physical-memory mapping every address space has. So no thread ever sees the slot empty while the stack is still mapped.
- **Checked:** a temporary check in `free_address_space` logged every kernel-heap page freed as a frame. Before the fix it caught the old address space freeing the dead thread's whole stack just before each panic. After the fix, 120 runs of `execrace` in a row freed none and passed.

## 1. Two threads calling execve at once

- **Before:** while thread B was still loading its program, thread A told it to end (`zap_siblings`). B then got to its own `zap_siblings` without checking whether it had been told to end, and told A to end too. Both exited. No status had been set, so the parent saw `exit(0)`.
- **Now** (`scheduler::zap_siblings`, `process::execve`, `scheduler::exit_with_status`): a thread that has already been told to end can't end the others. `zap_siblings` checks this under the scheduler's lock and returns false, and `execve` then frees the program it loaded and ends just that thread. One `execve` wins, as Linux's `de_thread` lets only one win.
  - The same rule covers `exit_group`. A thread that was already told to end only ends itself, so it doesn't close the files of a process whose `execve` is going on.
  - `clone` and `fork` from a thread that was told to end fail, so no new thread can appear while an `execve` waits for the others to go.

## 4. execve from a thread that isn't the first

- **Before:** the thread kept its own tid, so in the new program `gettid() != getpid()`, and `set_tid_address` returned the old tid.
- **Now** (`scheduler::replace_current_image`, `take_leader_slot`): a tid is a slot in the thread table plus that slot's generation. The thread that runs `execve` moves into the first thread's slot, so its tid becomes the pid, as Linux's `de_thread` swaps them.
  - The move happens with interrupts off. The thread is running, so it's in no queue, and the process has no other threads left by then.
  - While the other threads end, the first thread's slot is held for the exec'ing thread (`SchedulerState::held`), so a new thread can't take it. An `execve` that loses releases the hold, and so does the process's exit.
  - If the first thread ended long before and its slot has gone to another thread since, the exec'ing thread keeps its own tid. Linux would still give it the pid.

## 5. clear_child_tid survives execve

- **Before:** the address set by `set_tid_address` or CLONE_CHILD_CLEARTID was kept across `execve`. A thread exiting later in the new program wrote 0 there, at an address that meant nothing to that program.
- **Now:** `replace_current_image` clears it, as Linux does.

## 6. setpgid's checks

- **Before:** it checked only that the target was the caller or one of its children. `setpgid(0, 99999)` made up a group.
- **Now** (`scheduler::set_pgid`), as `kernel/sys.c` checks:

  | Case | Error |
  |---|---|
  | a negative pgid | EINVAL |
  | the tid of a thread that isn't its process's first | EINVAL |
  | neither the caller nor its child | ESRCH |
  | a child in another session | EPERM |
  | a child that has run `execve` since its fork | EACCES |
  | a session leader | EPERM |
  | a group, other than the process's own, that doesn't exist in the caller's session | EPERM |

  Each process now records whether it has exec'd (`Thread::execed`). `fork` clears it, and `execve` sets it. A program started by Velora's own `spawn` counts as exec'd. `pid` and `pgid` are read as `pid_t`: only the low 32 bits count.

## 7. setsid never failed

- **Now** (`scheduler::set_sid`): EPERM if the caller already leads a session, or if a process group named after it exists, which includes leading a group, as on Linux.

## 8. Futex argument checks and wakes

- **Now** (`src/futex.rs`, `scheduler::wake_futex`):
  - FUTEX_CLOCK_REALTIME with anything but FUTEX_WAIT_BITSET is ENOSYS.
  - FUTEX_WAIT_BITSET and FUTEX_WAKE_BITSET with a bitset of 0 are EINVAL.
  - FUTEX_REQUEUE and FUTEX_CMP_REQUEUE with a negative count to wake or requeue are EINVAL.
  - **Bitsets work.** Before, FUTEX_WAKE_BITSET ignored its bitset, so it could use up its count on a waiter with other bits, and the waiter it was meant for stayed asleep. Now each thread keeps the bits it waits for (`Thread::futex_bitset`, all of them for FUTEX_WAIT), and a wake passes over waiters it shares no bit with, without counting them.
  - **A wake isn't lost.** A waiter that was woken, but also had a signal pending or had just reached its timeout, returned EINTR or ETIMEDOUT, so the wake was swallowed. Now a wake marks the thread (`Thread::futex_woken`), and its wait returns 0 whatever else happened, as on Linux. The signal's handler runs as the call returns.
  - `op`, `val`, `val3` and the requeue count are read as ints. FUTEX_WAKE asked for 0 wakes 1, as Linux's `futex_wake` does.

## 9. Orphans, clone's other flags, and wait4's options

- **Orphans:** they had parent 0, so `getppid()` returned 0. Now they go to init (`scheduler::INIT_PID`, pid 1), as on Linux, and `getppid()` returns 1. A program Velora's `spawn` starts is init's child too, until whoever asked for it is set as its parent. Init is a kernel thread (`src/power.rs`), not a process in the table, so no thread ever has pid 1. Its children's exits are collected at once, and none are recorded.
- **clone** (`process::fork`), as Linux's `copy_process` checks:
  - CLONE_THREAD without CLONE_SIGHAND is EINVAL, and so is CLONE_SIGHAND without CLONE_VM.
  - CLONE_THREAD with stack 0 is allowed: the thread starts on the caller's stack.
  - **The exit signal** is the low byte of the flags, and above 64 is EINVAL. Before, it was always SIGCHLD. Now the parent gets that signal, or none for 0 (`Thread::exit_signal`). `fork` and `vfork` pass SIGCHLD, as the C libraries' clones do. A child whose exit signal isn't SIGCHLD is a "clone child": `wait4` finds it only with `__WCLONE`, which finds only those, or `__WALL`, which finds any. It isn't reaped at once when SIGCHLD is ignored.
  - **Without CLONE_VM**, these were ignored. CLONE_PARENT_SETTID now writes the child's pid in the caller's memory. CLONE_CHILD_SETTID writes it in the child's own memory, as the child first runs (`fork_trampoline`). CLONE_CHILD_CLEARTID is kept for the child's exit, as for a thread.
  - **CLONE_PARENT** makes the child the caller's sibling, with the caller's exit signal.
  - Only the low 32 bits of the flags count.
- **wait4:** option bits other than WNOHANG, WUNTRACED, WCONTINUED, `__WNOTHREAD`, `__WCLONE` and `__WALL` are EINVAL. `pid` is read as a `pid_t`.

## Not covered

- An exec'ing thread whose first thread ended long before, and whose slot has been reused since, keeps its own tid (see 4).
- ~~`setsid` doesn't detach the caller from its controlling terminal, because Velora's terminal has no notion of one.~~ It does since `pty.md`. `getsid` still ignores its argument and gives the caller's session.
- Flags for what Velora doesn't have (namespaces, ptrace, pidfds, CLONE_VFORK's wait) are accepted and do nothing.
- `fork` and `clone` from a thread that was told to end fail with EAGAIN. Linux restarts the call instead, and the thread ends before it runs again. A program can't see the difference.

## Found later (2026-12-22)

`signaltest`'s "SIGSTOP, two threads" failed now and then. Stopping had nothing to do with it: the test is just one where a thread ends right before the process does. There were two bugs, both older than the ext2 round:

- **Wrong exit status.** A thread ending by itself set the process's status to its own, even if another thread had called `exit_group` meanwhile. If it was the last one out, `wait` reported 0 instead of the real status. Now it leaves the status alone once the process is ending.
- **Threads never cleaned up.** Only one finished thread at a time can wait to be cleaned up. If two ended close together, the second could overwrite the first, which then kept its memory and one of the 32 thread slots until a restart. Now the place is checked again with interrupts off.

`sched_yield` was also missing (ENOSYS), and is there now. `proctest status` checks all three. It fails on the old kernel and passes on Linux.
