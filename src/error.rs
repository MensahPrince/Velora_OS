// ============================================================
// error.rs
// Why something couldn't be done, in the core's own words. Each system
// has numbers of its own for these, and gives its programs those: Linux's
// are in src/personality/linux/errno.rs.
// ============================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// Only for root, or for whoever owns it.
    NotPermitted,
    /// No file, or no part of its path.
    NotFound,
    NoSuchProcess,
    /// A signal came while it waited.
    Interrupted,
    DeviceFailed,
    /// A device or FIFO with nobody at the other end.
    NothingThere,
    TooManyArguments,
    NotAProgram,
    /// No such descriptor, or not open for that.
    NotOpen,
    NoChildren,
    /// It has to wait first. Whoever asked does that, and asks again: a
    /// program never sees this.
    MustWait,
    /// Not now, and it was told not to wait.
    WouldWait,
    OutOfMemory,
    /// The permissions don't allow it.
    AccessDenied,
    /// Not the program's own memory.
    BadAddress,
    Busy,
    /// A program that's running can't be written to.
    Running,
    AlreadyExists,
    OtherFilesystem,
    NoSuchDevice,
    NotADirectory,
    IsADirectory,
    InvalidArgument,
    TooManyOpen,
    /// It isn't a terminal, or can't do what was asked.
    NotForThisFile,
    FileTooLarge,
    DiskFull,
    /// Nothing there can be changed, by anybody.
    ReadOnly,
    /// A pipe or the like, which can only be read in order.
    NoPosition,
    TooManyLinks,
    /// Nobody is left to read it.
    NoReader,
    OutOfDomain,
    /// The answer doesn't fit where it should go.
    TooSmall,
    Deadlock,
    NameTooLong,
    NoSuchCall,
    NotEmpty,
    TooManyLinksFollowed,
    NoData,
    NotOnNetwork,
    ProtocolError,
    /// The number doesn't fit in the answer.
    TooLargeToTell,
    NotASocket,
    NoDestination,
    MessageTooLong,
    WrongSocketType,
    NoSuchOption,
    NoSuchProtocol,
    NoSuchSocketType,
    NotSupported,
    NoSuchAddressFamily,
    AddressInUse,
    AddressNotOurs,
    NetworkDown,
    NetworkUnreachable,
    ConnectionAborted,
    ConnectionReset,
    NoBuffers,
    AlreadyConnected,
    NotConnected,
    TimedOut,
    ConnectionRefused,
    HostDown,
    HostUnreachable,
    AlreadyUnderWay,
    UnderWay,
    /// A signal came before it had done anything, so it can start over.
    InterruptedEarly,
}
