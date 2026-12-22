// ============================================================
// signal.rs
// Signals: the numbers, each process's handlers / blocked mask / pending
// set, and what happens to a signal nobody handles. Sending them is in the
// scheduler (`scheduler::signal_pid`, `signal_group`), which owns the
// processes; delivering one to a program's own handler is in src/personality/linux/mod.rs,
// on the way back to ring 3 from a syscall.
//
// The numbers and the default actions are Linux's (signal(7)).
// ============================================================

pub const SIGHUP: u8 = 1;
pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
pub const SIGABRT: u8 = 6;
pub const SIGBUS: u8 = 7;
pub const SIGFPE: u8 = 8;
pub const SIGKILL: u8 = 9;
pub const SIGUSR1: u8 = 10;
pub const SIGSEGV: u8 = 11;
pub const SIGUSR2: u8 = 12;
pub const SIGPIPE: u8 = 13;
pub const SIGALRM: u8 = 14;
pub const SIGTERM: u8 = 15;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const SIGURG: u8 = 23;
pub const SIGWINCH: u8 = 28;

/// Signals 1 to 64.
pub const NSIG: usize = 64;

/// sigaction's special handler values.
pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;

// sa_flags bits.
/// Don't send the parent SIGCHLD when a child stops or continues.
pub const SA_NOCLDSTOP: u64 = 0x1;
/// Children that exit are reaped at once, with no exit status to wait for.
pub const SA_NOCLDWAIT: u64 = 0x2;
pub const SA_SIGINFO: u64 = 0x4;
pub const SA_RESTORER: u64 = 0x0400_0000;
pub const SA_ONSTACK: u64 = 0x0800_0000;
pub const SA_RESTART: u64 = 0x1000_0000;
pub const SA_NODEFER: u64 = 0x4000_0000;
pub const SA_RESETHAND: u64 = 0x8000_0000;

/// One signal's disposition: the kernel's `struct sigaction` (handler,
/// flags, restorer, mask), as `rt_sigaction` transfers it.
#[derive(Clone, Copy, Default)]
pub struct SigAction {
    pub handler: u64,
    pub flags: u64,
    pub restorer: u64,
    pub mask: u64,
}

// si_code values (siginfo's third word): who or what sent a signal.
pub const SI_USER: i32 = 0;
pub const SI_KERNEL: i32 = 0x80;
pub const SI_TKILL: i32 = -6;
pub const CLD_EXITED: i32 = 1;
pub const CLD_KILLED: i32 = 2;
pub const CLD_STOPPED: i32 = 5;
pub const CLD_CONTINUED: i32 = 6;
pub const SEGV_MAPERR: i32 = 1;
pub const SEGV_ACCERR: i32 = 2;
pub const FPE_INTDIV: i32 = 1;
pub const FPE_FLTDIV: i32 = 3;
pub const FPE_FLTOVF: i32 = 4;
pub const FPE_FLTUND: i32 = 5;
pub const FPE_FLTRES: i32 = 6;
pub const FPE_FLTINV: i32 = 7;
pub const ILL_ILLOPN: i32 = 2;
pub const BUS_ADRALN: i32 = 1;
pub const BUS_ADRERR: i32 = 2;

/// What a handler's siginfo says about a signal: why it was sent
/// (`code`), and, depending on that, who sent it (`pid`; for SIGCHLD, the
/// child) and the child's `status`, or the faulting address (`addr`).
/// Kept for each pending signal; a second one sent while the first is
/// still pending is merged into it (standard signals don't queue), so the
/// first one's details stay, as on Linux.
#[derive(Clone, Copy, Default)]
pub struct SigInfo {
    pub code: i32,
    pub pid: u32,
    /// The sender's (or child's) real user id.
    pub uid: u32,
    pub status: i32,
    pub addr: u64,
}

impl SigInfo {
    /// Sent by the kernel itself (Ctrl+C at the terminal, SIGHUP to an
    /// orphaned group, job control).
    pub const KERNEL: SigInfo = SigInfo { code: SI_KERNEL, pid: 0, uid: 0, status: 0, addr: 0 };

    /// Sent by process `pid`, run by user `uid`, with kill (SI_USER) or
    /// tgkill (SI_TKILL).
    pub fn from_process(code: i32, pid: u64, uid: u32) -> SigInfo {
        SigInfo { code, pid: pid as u32, uid, ..SigInfo::default() }
    }

    /// The 128-byte `siginfo_t` a handler gets for signal `sig`.
    pub fn to_bytes(&self, sig: u8) -> [u8; 128] {
        let mut out = [0u8; 128];
        out[0..4].copy_from_slice(&(sig as i32).to_le_bytes());
        out[8..12].copy_from_slice(&self.code.to_le_bytes());
        if self.addr != 0 {
            out[16..24].copy_from_slice(&self.addr.to_le_bytes()); // si_addr
        } else {
            out[16..20].copy_from_slice(&self.pid.to_le_bytes()); // si_pid
            out[20..24].copy_from_slice(&self.uid.to_le_bytes()); // si_uid
            out[24..28].copy_from_slice(&self.status.to_le_bytes()); // si_status, for SIGCHLD
        }
        out
    }
}

/// sigaltstack's flags: the thread is running on its alternate stack, or
/// has none.
pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;

/// A thread's alternate signal stack (`sigaltstack`), where handlers
/// installed with SA_ONSTACK run. `size` 0 means none.
#[derive(Clone, Copy, Default)]
pub struct AltStack {
    pub base: u64,
    pub size: u64,
}

impl AltStack {
    /// Whether `sp` is on this stack (so a handler interrupting code there
    /// stays where it is, rather than starting over at the top).
    pub fn contains(&self, sp: u64) -> bool {
        self.size != 0 && sp > self.base && sp - self.base <= self.size
    }
}

/// The signals a fault raises, delivered before any other pending signal
/// (as Linux's SYNCHRONOUS_MASK does): the faulting instruction can't go
/// on until its handler has run.
pub const SYNCHRONOUS: u64 = bit(SIGSEGV) | bit(SIGBUS) | bit(SIGILL) | bit(SIGTRAP) | bit(SIGFPE);

/// A process's signal state. Kept inline (no heap), like the rest of a
/// thread's scheduler entry, so it can be reached under any page table.
#[derive(Clone, Copy)]
pub struct SignalState {
    pub actions: [SigAction; NSIG],
    /// Signals the process has blocked (`sigprocmask`): they stay pending.
    pub blocked: u64,
    /// Signals sent but not yet acted on.
    pub pending: u64,
    /// The mask to restore once `sigsuspend`'s temporary one has done its
    /// job: when the handler that ends the wait returns.
    pub saved_mask: Option<u64>,
    /// Each pending signal's details, by signal number - 1.
    pub info: [SigInfo; NSIG],
    /// The thread's alternate signal stack. Not the process's: each
    /// thread has its own, as on Linux.
    pub alt_stack: AltStack,
}

impl SignalState {
    pub const fn new() -> SignalState {
        SignalState {
            actions: [SigAction { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 }; NSIG],
            blocked: 0,
            pending: 0,
            saved_mask: None,
            info: [SigInfo { code: 0, pid: 0, uid: 0, status: 0, addr: 0 }; NSIG],
            alt_stack: AltStack { base: 0, size: 0 },
        }
    }

    /// Make `signal` pending with `info`, unless it already is (then the
    /// first one's details stay). Whether the signal is ignored is the
    /// caller's to decide (`ignored`).
    pub fn post(&mut self, signal: u8, info: SigInfo) {
        if self.pending & bit(signal) == 0 {
            self.info[signal as usize - 1] = info;
        }
        self.pending |= bit(signal);
    }

    /// Whether `signal` would be thrown away on arrival: its handler is
    /// SIG_IGN, or SIG_DFL with nothing to do by default (SIGCHLD,
    /// SIGWINCH...). Never while it's blocked: the handler may have changed
    /// by the time it's unblocked, as Linux reasons.
    pub fn ignored(&self, signal: u8) -> bool {
        self.blocked & bit(signal) == 0 && self.handler_ignores(signal)
    }

    /// Whether `signal`'s handler throws it away: SIG_IGN, or SIG_DFL for
    /// a signal whose default is to be ignored.
    fn handler_ignores(&self, signal: u8) -> bool {
        match self.actions[signal as usize - 1].handler {
            SIG_IGN => true,
            SIG_DFL => default_action(signal) == DefaultAction::Ignore,
            _ => false,
        }
    }

    /// Drop pending signals that are now ignored: for `sigaction`
    /// changing a handler to SIG_IGN (or SIG_DFL, for a signal whose
    /// default is to be ignored). Blocked ones too: unlike a signal
    /// arriving, the handler is settled here, as Linux's do_sigaction
    /// reasons.
    pub fn drop_ignored(&mut self) {
        for signal in 1..=NSIG as u8 {
            if self.pending & bit(signal) != 0 && self.handler_ignores(signal) {
                self.pending &= !bit(signal);
            }
        }
    }

    /// What a child gets from `fork`: the same handlers and mask, nothing
    /// pending.
    pub fn for_fork(&self) -> SignalState {
        SignalState { pending: 0, saved_mask: None, ..*self }
    }

    /// What a new thread (`clone` with CLONE_THREAD) gets: the process's
    /// handlers and its creator's mask, nothing pending, and no alternate
    /// stack, which is per thread.
    pub fn for_thread(&self) -> SignalState {
        SignalState { pending: 0, saved_mask: None, alt_stack: AltStack::default(), ..*self }
    }

    /// What survives `execve`: handlers are reset to the default (the code
    /// they pointed into is gone), but ignored signals stay ignored and the
    /// mask and pending set carry over, as on Linux.
    pub fn for_exec(&self) -> SignalState {
        let mut next = *self;
        next.saved_mask = None;
        next.alt_stack = AltStack::default(); // it was in the old program's memory
        // Handled signals go back to their default action; ignored ones
        // stay ignored, losing their flags, mask and restorer, as Linux's
        // `flush_signal_handlers` resets them.
        for action in next.actions.iter_mut() {
            let ignored = action.handler == SIG_IGN;
            *action = SigAction::default();
            if ignored {
                action.handler = SIG_IGN;
            }
        }
        next
    }

    /// The next pending signal that isn't blocked (SIGKILL and SIGSTOP
    /// can't be blocked), if any: a fault's signal first (`SYNCHRONOUS`),
    /// then the lowest-numbered.
    pub fn next_deliverable(&self) -> Option<u8> {
        let unblockable = bit(SIGKILL) | bit(SIGSTOP);
        let ready = self.pending & (!self.blocked | unblockable);
        let first = if ready & SYNCHRONOUS != 0 { ready & SYNCHRONOUS } else { ready };
        (first != 0).then(|| first.trailing_zeros() as u8 + 1)
    }
}

/// The mask bit for signal `signal`.
pub const fn bit(signal: u8) -> u64 {
    1 << (signal - 1)
}

/// The signals whose default action stops a process.
pub const STOP_SIGNALS: u64 = bit(SIGSTOP) | bit(SIGTSTP) | bit(SIGTTIN) | bit(SIGTTOU);

/// What happens to a signal with no handler.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DefaultAction {
    Terminate,
    Ignore,
    /// Stop until SIGCONT (`process::stop`).
    Stop,
}

pub fn default_action(signal: u8) -> DefaultAction {
    match signal {
        SIGCHLD | SIGCONT | SIGURG | SIGWINCH => DefaultAction::Ignore,
        SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU => DefaultAction::Stop,
        _ => DefaultAction::Terminate,
    }
}

/// Send `signal` to every process in group `group`. Called by the terminal
/// for Ctrl+C. Does nothing for group 0 (no foreground group yet).
pub fn send_to_group(group: u64, signal: u8) {
    if group != 0 {
        crate::scheduler::signal_group(group, signal, SigInfo::KERNEL);
    }
}
