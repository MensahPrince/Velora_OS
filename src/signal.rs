// ============================================================
// signal.rs
// Signals: the numbers, each process's handlers / blocked mask / pending
// set, and what happens to a signal nobody handles. Sending them is in the
// scheduler (`scheduler::signal_pid`, `signal_group`), which owns the
// processes; delivering one to a program's own handler is in src/linux.rs,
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
}

impl SignalState {
    pub const fn new() -> SignalState {
        SignalState {
            actions: [SigAction { handler: SIG_DFL, flags: 0, restorer: 0, mask: 0 }; NSIG],
            blocked: 0,
            pending: 0,
            saved_mask: None,
        }
    }

    /// What a child gets from `fork`: the same handlers and mask, nothing
    /// pending.
    pub fn for_fork(&self) -> SignalState {
        SignalState { pending: 0, saved_mask: None, ..*self }
    }

    /// What survives `execve`: handlers are reset to the default (the code
    /// they pointed into is gone), but ignored signals stay ignored and the
    /// mask and pending set carry over, as on Linux.
    pub fn for_exec(&self) -> SignalState {
        let mut next = *self;
        next.saved_mask = None;
        for action in next.actions.iter_mut() {
            if action.handler != SIG_IGN {
                *action = SigAction::default();
            }
        }
        next
    }

    /// The lowest-numbered pending signal that isn't blocked (SIGKILL and
    /// SIGSTOP can't be blocked), if any.
    pub fn next_deliverable(&self) -> Option<u8> {
        let unblockable = bit(SIGKILL) | bit(SIGSTOP);
        let ready = self.pending & (!self.blocked | unblockable);
        (ready != 0).then(|| ready.trailing_zeros() as u8 + 1)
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
        crate::scheduler::signal_group(group, signal);
    }
}
