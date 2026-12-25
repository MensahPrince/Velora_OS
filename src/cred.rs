// ============================================================
// cred.rs
// Who a thread acts as: its user and group ids, its other groups, and its
// capabilities (the parts of root's power), with the rules for changing
// them and for what they allow. Everything here works on a `Credentials`
// value and knows nothing of the rest of the kernel but the scheduler,
// which keeps one for each thread.
//
// As on Linux, credentials belong to a thread, not a process: a C library's
// `setuid` changes every thread's itself, by signalling them. A new thread
// or `fork` child starts with a copy, and `execve` works out new ones
// (`for_exec`).
//
// Being root is having capabilities. Each check asks for the one it's
// about, and they come and go with uid 0: `setuid` to somebody else drops
// them, and running a program as root gives them back.
// ============================================================

use crate::error::Error;
use crate::ext2::{Inode, S_ISGID};
use crate::scheduler;

// The capabilities Velora checks (capability.h's numbers).
pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_SYS_PTRACE: u32 = 19;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_SYS_BOOT: u32 = 22;
pub const CAP_SYS_NICE: u32 = 23;
pub const CAP_SYS_RESOURCE: u32 = 24;
pub const CAP_SYS_TTY_CONFIG: u32 = 26;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_WAKE_ALARM: u32 = 35;
/// The last one there is (CAP_CHECKPOINT_RESTORE).
pub const CAP_LAST: u32 = 40;
const ALL: u64 = (1 << (CAP_LAST + 1)) - 1;
/// The ones about files, which go with the filesystem uid (`setfsuid`):
/// CHOWN, DAC_OVERRIDE, DAC_READ_SEARCH, FOWNER, FSETID, LINUX_IMMUTABLE,
/// MKNOD and MAC_OVERRIDE.
const FILE_CAPS: u64 = 0x1f | 1 << 9 | 1 << CAP_MKNOD | 1 << 32;

/// How many other groups a process can be in. (Linux allows 65536.)
pub const MAX_GROUPS: usize = 32;

/// What `may` is asked about, as the bits of a mode: 4, 2 and 1.
pub const READ: u16 = 4;
pub const WRITE: u16 = 2;
pub const EXECUTE: u16 = 1;

/// "Leave this one alone", for the calls that set several ids.
const KEEP: u32 = u32::MAX;

/// Real, effective, saved and filesystem id: a user's or a group's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ids {
    pub real: u32,
    pub effective: u32,
    pub saved: u32,
    pub file: u32,
}

impl Ids {
    const ROOT: Ids = Ids { real: 0, effective: 0, saved: 0, file: 0 };

    /// Whether `id` is one of the three an unprivileged process may change
    /// between.
    fn has(&self, id: u32) -> bool {
        [self.real, self.effective, self.saved].contains(&id)
    }

    /// setuid: with `privileged`, all of them; without, only the effective
    /// id, to the real or saved one.
    fn set(&mut self, id: u32, privileged: bool) -> Result<(), Error> {
        if id == KEEP {
            return Err(Error::InvalidArgument);
        }
        if privileged {
            (self.real, self.saved) = (id, id);
        } else if id != self.real && id != self.saved {
            return Err(Error::NotPermitted);
        }
        (self.effective, self.file) = (id, id);
        Ok(())
    }

    /// setreuid. The saved id follows the effective one if the real one is
    /// set, or the effective one is set to something new.
    fn set_two(&mut self, real: u32, effective: u32, privileged: bool) -> Result<(), Error> {
        let old = *self;
        if real != KEEP {
            if !privileged && real != old.real && real != old.effective {
                return Err(Error::NotPermitted);
            }
            self.real = real;
        }
        if effective != KEEP {
            if !privileged && !old.has(effective) {
                *self = old;
                return Err(Error::NotPermitted);
            }
            self.effective = effective;
        }
        if real != KEEP || (effective != KEEP && effective != old.real) {
            self.saved = self.effective;
        }
        self.file = self.effective;
        Ok(())
    }

    /// setresuid.
    fn set_three(&mut self, ids: [u32; 3], privileged: bool) -> Result<(), Error> {
        if !privileged && ids.iter().any(|&id| id != KEEP && !self.has(id)) {
            return Err(Error::NotPermitted);
        }
        for (to, id) in [&mut self.real, &mut self.effective, &mut self.saved].into_iter().zip(ids) {
            if id != KEEP {
                *to = id;
            }
        }
        self.file = self.effective;
        Ok(())
    }

    /// setfsuid, which returns the old one whether it worked or not.
    fn set_file(&mut self, id: u32, privileged: bool) -> u32 {
        let old = self.file;
        if id != KEEP && (privileged || id == old || self.has(id)) {
            self.file = id;
        }
        old
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Credentials {
    pub user: Ids,
    pub group: Ids,
    /// The first `group_count` of these.
    groups: [u32; MAX_GROUPS],
    group_count: usize,
    /// The capabilities it has now, may give itself, passes to programs
    /// that ask, and can ever get by running one.
    pub effective: u64,
    pub permitted: u64,
    pub inheritable: u64,
    pub bounding: u64,
    /// PR_SET_KEEPCAPS: keep the permitted ones when leaving uid 0.
    pub keep_capabilities: bool,
    /// PR_SET_NO_NEW_PRIVS: programs' set-user-ID bits do nothing.
    pub no_new_privileges: bool,
}

impl Credentials {
    pub const ROOT: Credentials = Credentials {
        user: Ids::ROOT,
        group: Ids::ROOT,
        groups: [0; MAX_GROUPS],
        group_count: 0,
        effective: ALL,
        permitted: ALL,
        inheritable: 0,
        bounding: ALL,
        keep_capabilities: false,
        no_new_privileges: false,
    };

    pub fn capable(&self, capability: u32) -> bool {
        self.effective & 1 << capability != 0
    }

    /// Its groups besides its own.
    pub fn groups(&self) -> &[u32] {
        &self.groups[..self.group_count]
    }

    /// Whether it's in group `gid`, as far as files go.
    pub fn in_group(&self, gid: u32) -> bool {
        self.group.file == gid || self.groups().contains(&gid)
    }

    // --------------------------------------------------------------
    // Files.
    // --------------------------------------------------------------

    /// Whether it may do all of `want` (READ, WRITE, EXECUTE) to `inode`:
    /// what the owner, the group or others may do, whichever it is, and
    /// only that one. Capabilities make up for it, but nobody can run a
    /// file that has no execute bit at all.
    pub fn may(&self, inode: &Inode, want: u16) -> Result<(), Error> {
        let bits = if self.user.file == inode.uid {
            inode.mode >> 6
        } else if self.in_group(inode.gid) {
            inode.mode >> 3
        } else {
            inode.mode
        };
        if bits & want == want {
            return Ok(());
        }
        let runnable = want & EXECUTE == 0 || inode.is_dir() || inode.mode & 0o111 != 0;
        let only_looking = want == READ || (inode.is_dir() && want & WRITE == 0);
        let allowed = (runnable && self.capable(CAP_DAC_OVERRIDE)) || (only_looking && self.capable(CAP_DAC_READ_SEARCH));
        if allowed { Ok(()) } else { Err(Error::AccessDenied) }
    }

    /// Whether it's the owner of `inode`, or may act as if it were.
    pub fn owns(&self, inode: &Inode) -> bool {
        self.user.file == inode.uid || self.capable(CAP_FOWNER)
    }

    /// Whether it may take the entry for `inode` out of `directory`, to
    /// remove or rename it: it has to be able to write to the directory,
    /// and if that's sticky (/tmp), own it or what's removed.
    pub fn may_remove(&self, directory: &Inode, inode: &Inode) -> Result<(), Error> {
        const STICKY: u16 = 0o1000;
        self.may(directory, WRITE | EXECUTE)?;
        if directory.mode & STICKY != 0 && self.user.file != directory.uid && !self.owns(inode) {
            return Err(Error::NotPermitted);
        }
        Ok(())
    }

    /// The mode `inode` has after chmod to `mode`: the set-group-ID bit is
    /// for those in the group.
    pub fn changed_mode(&self, inode: &Inode, mode: u16) -> u16 {
        let kept = if self.in_group(inode.gid) || self.capable(CAP_FSETID) { 0o7777 } else { 0o7777 & !S_ISGID };
        inode.kind() | (mode & kept)
    }

    /// Whether it may give `inode` to user `uid` and group `gid` (`None`:
    /// not asked for). Only root gives files away; an owner can pick among
    /// its own groups.
    pub fn may_chown(&self, inode: &Inode, uid: Option<u32>, gid: Option<u32>) -> bool {
        let owner = self.user.file == inode.uid;
        self.capable(CAP_CHOWN)
            || (uid.is_none_or(|uid| owner && uid == inode.uid)
                && gid.is_none_or(|gid| owner && (gid == inode.gid || self.in_group(gid))))
    }

    /// What's left of `inode`'s mode when its owner changes, or somebody
    /// without CAP_FSETID writes to it: no set-user-ID, nor set-group-ID
    /// if that's what the bit means (without group execute it's a mark for
    /// locking) or it's another group's.
    pub fn without_set_ids(&self, inode: &Inode) -> u16 {
        if inode.is_dir() {
            return inode.mode;
        }
        let group = inode.mode & 0o010 != 0 || !(self.in_group(inode.gid) || self.capable(CAP_FSETID));
        inode.mode & !(0o4000 | if group { S_ISGID } else { 0 })
    }

    /// As `access` checks: with the real ids, and the capabilities a
    /// program run by the real user would have.
    pub fn as_real(&self) -> Credentials {
        let mut real = *self;
        real.user.file = self.user.real;
        real.group.file = self.group.real;
        real.effective = if self.user.real == 0 { self.permitted } else { 0 };
        real
    }

    // --------------------------------------------------------------
    // Changing them.
    // --------------------------------------------------------------

    pub fn setuid(&mut self, uid: u32) -> Result<(), Error> {
        self.change_user(|ids, privileged| ids.set(uid, privileged))
    }

    pub fn setreuid(&mut self, real: u32, effective: u32) -> Result<(), Error> {
        self.change_user(|ids, privileged| ids.set_two(real, effective, privileged))
    }

    pub fn setresuid(&mut self, ids: [u32; 3]) -> Result<(), Error> {
        self.change_user(|user, privileged| user.set_three(ids, privileged))
    }

    pub fn setgid(&mut self, gid: u32) -> Result<(), Error> {
        self.group.set(gid, self.capable(CAP_SETGID))
    }

    pub fn setregid(&mut self, real: u32, effective: u32) -> Result<(), Error> {
        self.group.set_two(real, effective, self.capable(CAP_SETGID))
    }

    pub fn setresgid(&mut self, ids: [u32; 3]) -> Result<(), Error> {
        self.group.set_three(ids, self.capable(CAP_SETGID))
    }

    pub fn setfsgid(&mut self, gid: u32) -> u32 {
        self.group.set_file(gid, self.capable(CAP_SETGID))
    }

    /// setfsuid: the capabilities about files go and come with 0.
    pub fn setfsuid(&mut self, uid: u32) -> u32 {
        let old = self.user.set_file(uid, self.capable(CAP_SETUID));
        if old == 0 && self.user.file != 0 {
            self.effective &= !FILE_CAPS;
        } else if old != 0 && self.user.file == 0 {
            self.effective |= self.permitted & FILE_CAPS;
        }
        old
    }

    /// Change the user ids, and the capabilities with them
    /// (capabilities(7)): they all go when none of the ids is 0 any more,
    /// and the effective ones when the effective id isn't.
    fn change_user(&mut self, change: impl FnOnce(&mut Ids, bool) -> Result<(), Error>) -> Result<(), Error> {
        let old = self.user;
        change(&mut self.user, self.effective & 1 << CAP_SETUID != 0)?;
        if old.has(0) && !self.user.has(0) && !self.keep_capabilities {
            self.permitted = 0;
            self.effective = 0;
        }
        if old.effective == 0 && self.user.effective != 0 {
            self.effective = 0;
        } else if old.effective != 0 && self.user.effective == 0 {
            self.effective = self.permitted;
        }
        Ok(())
    }

    pub fn setgroups(&mut self, groups: &[u32]) -> Result<(), Error> {
        if !self.capable(CAP_SETGID) {
            return Err(Error::NotPermitted);
        }
        if groups.len() > MAX_GROUPS || groups.contains(&KEEP) {
            return Err(Error::InvalidArgument);
        }
        self.groups = [0; MAX_GROUPS];
        self.groups[..groups.len()].copy_from_slice(groups);
        self.groups[..groups.len()].sort_unstable(); // as Linux keeps them
        self.group_count = groups.len();
        Ok(())
    }

    /// capset: it can only give up what it has, but for the inheritable
    /// ones, which CAP_SETPCAP can add from the bounding set.
    pub fn capset(&mut self, effective: u64, permitted: u64, inheritable: u64) -> Result<(), Error> {
        let (effective, permitted, inheritable) = (effective & ALL, permitted & ALL, inheritable & ALL);
        if inheritable & !(self.inheritable | self.permitted) != 0 && !self.capable(CAP_SETPCAP)
            || inheritable & !(self.inheritable | self.bounding) != 0
            || permitted & !self.permitted != 0
            || effective & !permitted != 0
        {
            return Err(Error::NotPermitted);
        }
        (self.effective, self.permitted, self.inheritable) = (effective, permitted, inheritable);
        Ok(())
    }

    /// The credentials the program in `file` runs with: its owner's if it's
    /// set-user-ID, its group's if it's set-group-ID, and root's
    /// capabilities if that makes it root.
    pub fn for_exec(&self, file: &Inode) -> Credentials {
        let mut new = *self;
        if !self.no_new_privileges {
            if file.mode & 0o4000 != 0 {
                new.user.effective = file.uid;
            }
            if file.mode & (S_ISGID | 0o010) == S_ISGID | 0o010 {
                new.group.effective = file.gid;
            }
        }
        for ids in [&mut new.user, &mut new.group] {
            (ids.saved, ids.file) = (ids.effective, ids.effective);
        }
        let root = new.user.real == 0 || new.user.effective == 0;
        new.permitted = if root { self.bounding | self.inheritable } else { 0 };
        new.effective = if new.user.effective == 0 { new.permitted } else { 0 };
        new.keep_capabilities = false;
        new
    }

    /// Whether a program running with these gained something its user
    /// doesn't have (AT_SECURE): its C library then ignores LD_PRELOAD and
    /// the like.
    pub fn gained(&self) -> bool {
        self.user.effective != self.user.real || self.group.effective != self.group.real
    }

    // --------------------------------------------------------------
    // Other processes.
    // --------------------------------------------------------------

    /// Whether it may send `target` signals.
    pub fn may_signal(&self, target: &Credentials) -> bool {
        let theirs = [target.user.real, target.user.saved];
        theirs.contains(&self.user.real) || theirs.contains(&self.user.effective) || self.capable(CAP_KILL)
    }

    /// Whether it may change how `target` is scheduled.
    pub fn may_schedule(&self, target: &Credentials) -> bool {
        self.user.effective == target.user.real || self.user.effective == target.user.effective || self.capable(CAP_SYS_NICE)
    }

    /// Whether it may see and set `target`'s resource limits: only if
    /// they're the same user and group through and through.
    pub fn may_limit(&self, target: &Credentials) -> bool {
        let same = |mine: u32, ids: &Ids| [ids.real, ids.effective, ids.saved].iter().all(|&id| id == mine);
        (same(self.user.real, &target.user) && same(self.group.real, &target.group)) || self.capable(CAP_SYS_RESOURCE)
    }
}

/// The running thread's credentials.
pub fn current() -> Credentials {
    scheduler::current_credentials()
}

/// NotPermitted unless the running thread has `capability`.
pub fn require(capability: u32) -> Result<(), Error> {
    if current().capable(capability) { Ok(()) } else { Err(Error::NotPermitted) }
}

/// Change the running thread's credentials with `change`; an error leaves
/// them as they were.
pub fn update<R>(change: impl FnOnce(&mut Credentials) -> Result<R, Error>) -> Result<R, Error> {
    let old = current();
    let mut new = old;
    let result = change(&mut new)?;
    scheduler::set_current_credentials(new);
    // What it had in memory as somebody else isn't its new user's to see
    // (as Linux's `commit_creds`).
    if [old.user, old.group].map(|ids| (ids.effective, ids.file)) != [new.user, new.group].map(|ids| (ids.effective, ids.file)) {
        scheduler::set_dumpable(false);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(uid: u32, gid: u32) -> Credentials {
        let mut cred = Credentials::ROOT;
        cred.setgid(gid).unwrap();
        cred.setuid(uid).unwrap();
        cred
    }

    #[test_case]
    fn leaving_root_drops_capabilities_for_good() {
        let mut cred = user(1000, 100);
        assert_eq!((cred.effective, cred.permitted), (0, 0));
        assert_eq!(cred.setuid(0), Err(Error::NotPermitted));
        assert_eq!(cred.setgroups(&[0]), Err(Error::NotPermitted));
        assert_eq!(cred.setresuid([KEEP, 0, KEEP]), Err(Error::NotPermitted));
    }

    #[test_case]
    fn saved_uid_lets_root_come_back() {
        let mut cred = Credentials::ROOT;
        cred.setresuid([KEEP, 1000, KEEP]).unwrap();
        assert_eq!(cred.effective, 0);
        cred.setuid(0).unwrap();
        assert_eq!((cred.user.effective, cred.effective), (0, ALL));
    }

    #[test_case]
    fn failed_change_leaves_ids_alone() {
        let mut cred = user(1000, 100);
        let before = cred;
        assert_eq!(cred.setreuid(1000, 5), Err(Error::NotPermitted));
        assert_eq!(cred, before);
    }
}
