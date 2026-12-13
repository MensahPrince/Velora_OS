# Signals audit 1

The first audit's signals reviewer compared Velora's signal handling with Linux's (`kernel/signal.c`, `arch/x86/kernel/signal*.c`, `arch/x86/kernel/traps.c`). It found no way for a program to crash the kernel or gain privilege. It made 10 findings about behaviour that differs from Linux. One of them, the fixed MXCSR mask, was fixed with the crashes (`crashes_audit_1.md`, item 6). This file covers the other nine, all fixed on branch `fix/signals`.

## How it was checked

`disk/signaltest.c` has 37 checks in nine parts. `signaltest NAME` runs one part.

- **On Linux:** 35 checks in eight parts pass on this Linux machine. The `killall` part isn't run there, because `kill(-1)` would reach every process of the user.
- **On the old kernel:** most parts fail, and `killall` hangs, because `kill(-1)` did nothing.
- **On the fixed kernel:** all nine parts pass, and so do the other test programs: polltest, crashtest, filetest, mmaptest, memtest, threadtest, sigtest, nxtest, piestatic, dyntest, dynpie and hello. `cargo test` passes too.
- **In the shell:** Ctrl+C, Ctrl+Z, `jobs`, `fg`, background jobs and `wait` all still work in BusyBox's shell.

## 1. The signal frame is Linux's `rt_sigframe`

- **Before:** the handler's third argument pointed at Velora's own list of 18 registers. A handler reading `uc->uc_mcontext.gregs[REG_RIP]` read siginfo bytes instead. musl's `pthread_cancel` reads the interrupted RIP there, so it couldn't cancel a thread blocked in a syscall. A handler writing `uc_sigmask` wrote past the frame.
- **Now** (`process::deliver_pending`, `process::sigreturn`): the frame is laid out as Linux's:
  - the restorer's address;
  - a `ucontext_t`: uc_flags, uc_link, uc_stack, then `struct sigcontext` (r8 … r15, rdi, rsi, rbp, rbx, rdx, rax, rcx, rsp, rip, eflags, selectors, err, trapno, oldmask, cr2, fpstate), then uc_sigmask;
  - siginfo.

  The fxsave image sits above the frame, 64-byte aligned, where `fpstate` points. `rt_sigreturn` reads the registers, the mask and the FPU state back from those places. A handler can therefore resume somewhere else by changing `gregs[REG_RIP]`, or change the mask it returns to. A NULL `fpstate` restores a clean FPU state, as on Linux. The checks on RIP, RSP and RFLAGS are unchanged.

## 2. CPU faults reach handlers, with the right signal

- **Before:** every ring-3 exception killed the process as SIGSEGV, so `1/0` was reported as "Segmentation fault", and no handler ever ran.
- **Now** (`interrupts::fault_stub!`, `fault_common`, `fault_body`): each exception a program can cause has a hand-written entry stub that saves every register, like the timer's. `fault_body` resolves copy-on-write faults as before and still panics for a fault in ring 0. For a ring-3 fault it raises the signal Linux would:

  | Fault | Signal and siginfo |
  |---|---|
  | divide error | SIGFPE, FPE_INTDIV |
  | x87 or SSE floating-point exception | SIGFPE, coded from the status bits |
  | invalid opcode | SIGILL, ILL_ILLOPN, at the instruction |
  | page fault | SIGSEGV, SEGV_MAPERR or SEGV_ACCERR, at the address in CR2 |
  | protection fault, overflow, bound | SIGSEGV, SI_KERNEL |
  | alignment check | SIGBUS, BUS_ADRALN |
  | segment faults | SIGBUS |

  The signal is then delivered as at a timer interrupt. As Linux's `force_sig` does, a blocked or ignored fault signal is unblocked and reset to its default, because the instruction would only fault again, so the process dies of it. Fault signals are delivered before any other pending signal (`signal::SYNCHRONOUS`). Faults are logged on the serial port instead of the console.

## 3. SA_RESTART

- **Before:** the flag was never read. A blocking call that a handler interrupted always failed with EINTR.
- **Now:** `read`, `write`, `wait4`, futex waits without a timeout, and the terminal's job-control wait return the internal `linux::ERESTARTSYS` (512) when interrupted. On the way out, `process::deliver_signals` turns it into EINTR. If the handler has SA_RESTART, the frame instead saves a context with RIP moved back over the 2-byte `syscall` instruction and the syscall number back in RAX, so the call starts again when the handler returns. If no handler runs at all, the call restarts at once. `poll`, `select`, `nanosleep`, `pause` and `sigsuspend` keep returning EINTR, as on Linux.

## 4. Children reaped at once when SIGCHLD is ignored

- **Before:** every exit was recorded, so a parent that ignored SIGCHLD to avoid zombies filled the 64-slot table of exit records, and later exit statuses were dropped.
- **Now** (`scheduler::record_exit`): when the parent's SIGCHLD handler is SIG_IGN, or it has SA_NOCLDWAIT, no record is kept. `wait` waits for the remaining children and gives ECHILD once all of them are gone.

## 5. Handlers start with a clean FPU state

- **Before:** a handler inherited the interrupted code's x87 and SSE control state, such as rounding mode or flush-to-zero.
- **Now:** after the state is saved in the frame, the handler gets a fresh one (control word 0x037F, MXCSR 0x1F80), as Linux's `fpu__clear_user_states` gives it.

## 7. `sigaltstack`

- **Before:** the call returned 0 and did nothing, without writing `oss`.
- **Now** (`process::sigaltstack`): each thread has its own alternate stack (`SignalState::alt_stack`). A new thread starts without one, `fork` keeps it, and `execve` clears it.
  - `oss` reports the stack, with SS_ONSTACK while running on it, or SS_DISABLE if there's none.
  - Changing the stack while on it is EPERM, and a stack under MINSIGSTKSZ is ENOMEM.
  - A handler installed with SA_ONSTACK runs at the top of the stack, unless it's already running there. A frame that would run off its bottom kills the process.
  - `uc_stack` in the frame describes the stack.
  - A stack overflow can now be caught on the alternate stack.

## 8. siginfo says who sent the signal

- **Before:** every handler got SI_KERNEL with no sender.
- **Now:** each pending signal keeps a `SigInfo`. If the signal is sent again while still pending, the first sender's details stay, as on Linux.
  - `kill` sends SI_USER with the sender's pid, and `tgkill`/`tkill` send SI_TKILL.
  - SIGCHLD carries CLD_EXITED or CLD_KILLED with the child's pid and exit code or signal, and CLD_STOPPED or CLD_CONTINUED for job control.
  - A fault carries its code and address.
  - Signals the kernel sends (Ctrl+C, SIGHUP to orphaned groups, job control) get SI_KERNEL.

## 9. Argument checks and ignored signals

- `rt_sigaction` and `rt_sigprocmask` return EINVAL unless `sigsetsize` is 8.
- `rt_sigpending` (syscall 127) existed nowhere before. It now returns the pending signals that are blocked.
- A signal that's ignored and not blocked is dropped when it arrives, after its side effects (SIGCONT still resumes a stopped process).
- When `sigaction` sets a handler to SIG_IGN, or to SIG_DFL for a signal whose default is to be ignored, the signal is removed wherever it's pending in the process, in every thread, even if blocked, as Linux's `do_sigaction` does.

## 10. `kill(-1, sig)`

- **Before:** it did nothing and returned 0.
- **Now** (`scheduler::signal_all`): the signal goes to every process except the kernel's own threads, process 1 and the sender. The result is ESRCH if there was none, so `kill -TERM -1` in a shell that has no other processes reports "No such process", as Linux would.

## Not covered

- Real-time signals (32–64) don't queue: each one is kept once, like a standard signal.
- `SS_AUTODISARM` is accepted but has no effect.
- `rt_sigreturn` doesn't apply changes a handler makes to `uc_stack`.
- A signal handler's frame doesn't use the XSAVE format, only fxsave, so AVX state isn't saved. Velora doesn't enable AVX.
- `kill(-1)` and the SIGCHLD codes don't account for core dumps: there are none.
